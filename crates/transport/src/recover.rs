//! When to restart str0m's bandwidth estimator: after a collapse the link does not confirm.
//!
//! str0m cuts its estimate to 85% of what the link just acknowledged as soon as the delay rises for
//! a moment. While a stream sends little, that is next to nothing whatever the link carries: a
//! 40 Mb/s phone link was seen to fall to 0.5 Mb/s and back. From there the estimate grows 8% a
//! second, unless a probe happens to go out, and probes stop while the stream fills more than 65% of
//! the estimate, which a moving picture always does. To ignore the low estimate in the host would
//! not help, as str0m paces the video by it.
//!
//! So [`Recover`] looks at each stats report, one a second, and asks for a restart when the raw
//! estimate is under half of both its best of the last 60 s and the ceiling, while the link looks
//! healthy: the round trip is close to its smallest of the last 2 min and hardly anything is lost.
//! If the link did get slower, a queue raises the round trip and nothing happens. The restart
//! (`Session::check_estimate`) throws str0m's estimator away and starts one at half the collapsed
//! estimate, whose start-up probes go at 3 and 6 times that and then double for as long as they
//! measure at least 70% of their rate. No rate is taken up again without a probe that measured it.
//!
//! What keeps it from doing harm:
//!
//! - Restarts are at least 4 s apart, and the wait doubles, up to 64 s, each time the estimate is not
//!   at twice the collapsed one at the report 2 s later. A probe that overstated the link, and was cut
//!   again by then, counts as failed too.
//! - A new estimator can't cut on delay for its first 500 ms, for want of an acknowledged rate. That
//!   is why the round trip has to be low to begin with.
//! - Nothing happens in the first reports after connecting: str0m's own start-up probes are still
//!   out, and the estimate a connection starts from is a guess, so falling below it is no collapse.
//!   The host's hold of the first frames is over long before that.
//! - A report without a loss figure means that no feedback came for the last second. The round trip
//!   in it is an old one then, so it is not taken as a healthy link. A connection over which nothing
//!   is sent has no feedback either, so it is left alone.
//! - When the connection comes back after an interruption, or the browser's address changes, it may
//!   run over another network, so what was learned is forgotten.
//!
//! One connection has one estimate, whichever number of monitors it carries; opening a second one
//! raises the ceiling, which by itself is no collapse, as the best estimate counts too. Over TCP
//! nothing is lost on the way, but a queue shows in the round trip all the same.
//!
//! # What a stream that does not collapse needs
//!
//! In the simulation (`session::sim`) the probes of a restart add no queue worth mentioning. On a
//! slow link the queue comes from the stream being up: a collapsed one can't fill a link, one that
//! works does. Two rules keep that in bounds. Each was measured alone and with the other, and is here
//! because something gets worse without it. They go with the restart, as they matter with it.
//!
//! *The raw estimate.* What str0m reports as an event is the average of its changes in the last 3 s.
//! After a spell of many low values a recovery reaches the encoder up to 3 s late, and after a fall
//! the encoder goes on at the old rate while str0m already paces by the new one, so frames dam up and
//! go out in one go when the estimate rises.
//!
//! - It begins after a restart, and when the raw estimate is under half or over twice what the host
//!   has: the host gets the raw estimate from the stats, once a second.
//! - It ends with the first average that comes after [`RAW_FOR`], which the host then gets. Until one
//!   does the raw one goes on, as str0m reports the average only when it moves by 5%, and the host
//!   would be left with an old value for as long as the estimate stands still.
//!
//! *A blind estimator.* str0m 0.24.1 remembers the last [`REMEMBERED`] packets sent. When the feedback
//! takes longer than those, it finds none of them in it and keeps its estimate whatever happens; over
//! a deep queue, as TCP has, for good. The stats have no round trip then. But they have none either
//! while the network is gone, and on a link that is only long and fast: at 80 Mb/s those packets
//! are 120 ms.
//!
//! - It counts as blind when there was no round trip in [`BLIND_REPORTS`] reports in a row, though
//!   the browser was heard and the packets span [`BLIND_SLACK`] more than the smallest round trip.
//!   Feedback that takes longer than that has a queue in front of it.
//! - The estimator then starts over from a quarter of its estimate, and the host gets that. At a
//!   quarter of the rate the packets span four times as long. If that is not enough, it does so again.
//! - It ends with the first round trip in the stats. The start-up probes find the way back up.
//!
//! Two rules were tried and left out:
//!
//! - To forget the smallest round trip when the present one stays long. It let restarts through sooner
//!   after a change of cells, but it can't tell that from a queue the stream is unable to drain, and a
//!   restart there makes the queue longer. Without it a longer way blocks restarts for up to 2 min, in
//!   which the estimate recovers as it does in str0m.
//! - To hold the host under the estimate while the round trip stays long, so that a standing queue
//!   drains. It made the sound better on links of 1 to 2 Mb/s, but round trips that only jitter, as a
//!   phone's do, look the same, and it held the host down on a healthy link.
//!
//! *Reconnecting:* a new connection starts from the last one's estimate. If that had collapsed
//! without the link confirming it, [`start_estimate`] starts it higher.
//!
//! Measurement switch (GOAL-50 G-D37): `WS_G50_RESTART=old`, read once per process, never restarts
//! and hands over and keeps the estimate as before. It turns off everything here.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use str0m::net::Protocol;
use ws_diag::diag;

/// The estimate has collapsed when it is under this part of its best.
const COLLAPSE: u64 = 2;
/// How long the best estimate counts.
const BEST_FOR: Duration = Duration::from_secs(60);
/// How long the smallest round trip counts.
const RTT_MIN_FOR: Duration = Duration::from_secs(120);
/// The round trip may be this much over the smallest, or half of it if that is more.
const RTT_SLACK: Duration = Duration::from_millis(30);
/// More loss than this confirms the collapse.
const MAX_LOSS: f32 = 0.02;
/// Stats reports before the first restart, as many as str0m gets for its start-up probes.
const SETTLING_REPORTS: u32 = 4;
/// Between two restarts, at first and at most.
const FIRST_WAIT: Duration = Duration::from_secs(4);
const MAX_WAIT: Duration = Duration::from_secs(64);
/// A restart is judged by the first report this long after it.
const JUDGE_AFTER: Duration = Duration::from_secs(2);
/// After a collapse or a restart the host gets the raw estimate for at least this long.
const RAW_FOR: Duration = Duration::from_secs(4);
/// Packets sent that str0m can still find in the feedback.
const REMEMBERED: f64 = 1000.0;
/// The estimator is blind after this many reports in a row without a round trip...
const BLIND_REPORTS: u32 = 2;
/// ...if those packets span this much more than the smallest one; feedback itself takes up to 50 ms.
const BLIND_SLACK: Duration = Duration::from_millis(150);
/// It then starts over from this part of its estimate.
const BLIND_CUT: u64 = 4;
/// The lowest estimate a new estimator starts from.
const MIN_START_BPS: u64 = 300_000;

/// Whether a collapsed estimate is restarted: yes unless the measurement switch `WS_G50_RESTART=old`
/// is set (see the module docs). Read once.
fn restarts() -> bool {
    static RESTARTS: OnceLock<bool> = OnceLock::new();
    *RESTARTS.get_or_init(|| {
        let restarts = restarts_from_switch(std::env::var("WS_G50_RESTART").ok().as_deref());
        diag!("g50_switch", "name=WS_G50_RESTART old={}", !restarts);
        if !restarts {
            tracing::info!("WS_G50_RESTART=old: a collapsed bandwidth estimate is left to recover");
        }
        restarts
    })
}

/// It restarts unless the switch says `old`.
fn restarts_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// Whether a round trip has a queue in it.
fn is_queued(rtt: Duration, rtt_min: Duration) -> bool {
    rtt > rtt_min + RTT_SLACK.max(rtt_min / 2)
}

/// What one stats report says, for [`Recover::report`]. Rates are in bits per second.
#[derive(Debug, Clone, Copy)]
pub struct Report {
    /// str0m's own estimate, not the averaged one it reports as an event.
    pub estimate: u64,
    /// Of the packet acknowledged last.
    pub rtt: Option<Duration>,
    /// Over the last second; `None` if no feedback came in it.
    pub loss: Option<f32>,
    /// RTP packets sent since the last report, padding among them.
    pub packets: u64,
    /// The browser was heard since the last report: some RTCP came, if only too late for str0m.
    pub heard: bool,
    /// The most str0m may be told to look for.
    pub ceiling: u64,
    /// How the browser is reached.
    pub path: Option<(Protocol, SocketAddr)>,
    pub now: Instant,
}

/// A restart, and what it was based on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Restart {
    /// The collapsed estimate.
    pub estimate: u64,
    /// The best estimate of the last 60 s.
    pub best: u64,
    pub rtt: Duration,
    pub rtt_min: Duration,
    pub loss: f32,
    /// How long after the last one it could come.
    pub wait: Duration,
    pub at: Instant,
}

impl Restart {
    /// What the new estimator starts from: its first probes go at 1.5 and 3 times the collapsed
    /// estimate.
    pub fn start_bps(&self) -> u64 {
        (self.estimate / 2).max(MIN_START_BPS)
    }
}

/// How a restart turned out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Judged {
    pub restart: Restart,
    /// The estimate now.
    pub estimate: u64,
    /// It is at least twice the collapsed one.
    pub doubled: bool,
}

impl Judged {
    /// The word for it in the log. An estimate that is just what the new estimator started from means
    /// that nothing was measured since. As the start has a lower limit, that can be twice the
    /// collapsed estimate all the same, which is no recovery.
    pub fn result(&self) -> &'static str {
        if self.estimate == self.restart.start_bps() {
            "unanswered"
        } else if self.doubled {
            "recovered"
        } else {
            "still_low"
        }
    }
}

/// What a report leads to.
#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    /// The last restart, once it can be judged.
    pub judged: Option<Judged>,
    pub restart: Option<Restart>,
    /// The estimator is blind: start it over from this many bits per second, well under what it has.
    pub slow_down: Option<u64>,
    /// The estimate to give the host now, in bits per second.
    pub target: Option<u64>,
}

#[derive(Debug)]
struct Sample {
    at: Instant,
    /// `None` when it is no more than the guess the connection started from.
    estimate: Option<u64>,
    rtt: Option<Duration>,
}

/// Decides when to restart the estimator, and what the host gets; see the module docs.
#[derive(Debug)]
pub struct Recover {
    enabled: bool,
    /// The estimate the connection started from.
    start: u64,
    /// Reports since the connection came up, up to [`SETTLING_REPORTS`].
    reports: u32,
    path: Option<(Protocol, SocketAddr)>,
    /// The reports of the last [`RTT_MIN_FOR`], oldest first.
    samples: VecDeque<Sample>,
    last_restart: Option<Instant>,
    wait: Duration,
    /// A restart not judged yet.
    pending: Option<Restart>,
    /// The best estimate, and when it was, if the current one has collapsed and the link denied it
    /// the last time it said anything.
    unconfirmed: Option<(u64, Instant)>,
    /// The host gets the raw estimate, at least until then.
    raw_until: Option<Instant>,
    /// That time is over, and the next average ends it.
    raw_done: bool,
    /// The connection came up anew while the host had the raw estimate, so it gets that with the next
    /// report.
    resync: bool,
    /// The estimate the host was given last.
    given: u64,
    /// Reports in a row in which the estimator looked blind.
    blind: u32,
}

impl Recover {
    /// For a connection whose estimate starts at `start`.
    pub fn new(start: u64) -> Self {
        Self::with_enabled(start, restarts())
    }

    /// Restarts or not whatever the environment says; outside this module for tests.
    pub(crate) fn with_enabled(start: u64, enabled: bool) -> Self {
        Self {
            enabled,
            start,
            reports: 0,
            path: None,
            samples: VecDeque::new(),
            last_restart: None,
            wait: FIRST_WAIT,
            pending: None,
            unconfirmed: None,
            raw_until: None,
            raw_done: false,
            resync: false,
            given: start,
            blind: 0,
        }
    }

    /// The connection came up, for the first time or again: what is known of the link may no longer
    /// hold.
    pub fn connected(&mut self) {
        self.forget_link();
        self.path = None;
        self.resync |= self.raw_until.take().is_some();
    }

    fn forget_link(&mut self) {
        self.reports = 0;
        self.samples.clear();
        self.wait = FIRST_WAIT;
        self.unconfirmed = None;
    }

    /// The connection went down: a restart that can't be judged any more.
    pub fn disconnected(&mut self) -> Option<Restart> {
        self.pending.take()
    }

    /// The last restart while it is not judged.
    #[cfg(test)]
    pub fn last_restarted(&self) -> Option<Restart> {
        self.pending
    }

    /// Takes the stats report of a connection that is up.
    pub fn report(&mut self, r: &Report) -> Verdict {
        if !self.enabled {
            return Verdict::default();
        }
        if r.path.is_some() {
            let before = std::mem::replace(&mut self.path, r.path);
            if before.is_some() && before != r.path {
                self.forget_link();
            }
        }
        self.raw_done = self.raw_until.is_some_and(|until| r.now >= until);
        let settling = self.reports < SETTLING_REPORTS;
        self.reports = (self.reports + 1).min(SETTLING_REPORTS);
        while self
            .samples
            .front()
            .is_some_and(|s| r.now.saturating_duration_since(s.at) > RTT_MIN_FOR)
        {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample {
            at: r.now,
            // A probe raised one that is above the start.
            estimate: (!settling || r.estimate > self.start).then_some(r.estimate),
            // Without feedback it is still the last one's.
            rtt: r.rtt.filter(|_| r.loss.is_some()),
        });
        let judged = self.judge(r);
        let resync = std::mem::take(&mut self.resync);
        let slow_down = self.slow_down(r);
        if let Some(bps) = slow_down {
            self.given = bps;
            // Feedback that late confirms that the link is slow.
            self.unconfirmed = None;
            self.raw_until = Some(r.now + RAW_FOR);
            self.raw_done = false;
            return Verdict {
                judged,
                slow_down,
                target: slow_down,
                ..Verdict::default()
            };
        }
        // The report of a restart still has the collapsed estimate, which the first probes raise well
        // before the next one. The host only needs it if it is still far above.
        let apart = |low: u64, high: u64| low.saturating_mul(COLLAPSE) < high;
        let lags = !settling && (apart(r.estimate, self.given) || apart(self.given, r.estimate));
        let hand_over = lags || resync;
        let was_raw = self.raw_until.is_some();
        if hand_over {
            self.raw_until = Some(r.now + RAW_FOR);
            self.raw_done = false;
        }
        let collapse = self.collapse(r);
        // No feedback says nothing either way.
        if r.loss.is_some() {
            self.unconfirmed = collapse.as_ref().map(|(_, best_at)| (best_at.0, best_at.1));
        }
        let waited = self
            .last_restart
            .is_none_or(|at| r.now.saturating_duration_since(at) >= self.wait);
        let restart = collapse
            .filter(|_| !settling && waited)
            .map(|(restart, _)| restart);
        if let Some(restart) = restart {
            self.last_restart = Some(r.now);
            self.pending = Some(restart);
            self.raw_until = Some(r.now + RAW_FOR);
            self.raw_done = false;
        }
        let target = (hand_over || was_raw && restart.is_none()).then_some(r.estimate);
        self.given = target.unwrap_or(self.given);
        Verdict {
            judged,
            restart,
            target,
            slow_down,
        }
    }

    /// The smallest round trip of the last [`RTT_MIN_FOR`].
    fn rtt_min(&self) -> Option<Duration> {
        self.samples.iter().filter_map(|s| s.rtt).min()
    }

    /// What to slow down to, if the estimator has been blind for long enough; see the module docs.
    fn slow_down(&mut self, r: &Report) -> Option<u64> {
        let looks_blind = self.rtt_min().is_some_and(|rtt_min| {
            let wait = (rtt_min + BLIND_SLACK).as_secs_f64();
            r.rtt.is_none() && r.heard && r.packets as f64 * wait < REMEMBERED
        });
        self.blind = if looks_blind { self.blind + 1 } else { 0 };
        if self.blind < BLIND_REPORTS || r.estimate <= MIN_START_BPS {
            return None;
        }
        self.blind = 0;
        Some((r.estimate / BLIND_CUT).max(MIN_START_BPS))
    }

    /// How the last restart turned out, once it is old enough; sets the wait for the next.
    fn judge(&mut self, r: &Report) -> Option<Judged> {
        let restart = self
            .pending
            .take_if(|p| r.now.saturating_duration_since(p.at) >= JUDGE_AFTER)?;
        let doubled = r.estimate >= restart.estimate.saturating_mul(2);
        self.wait = if doubled {
            FIRST_WAIT
        } else {
            (self.wait * 2).min(MAX_WAIT)
        };
        Some(Judged {
            restart,
            estimate: r.estimate,
            doubled,
        })
    }

    /// The restart this report calls for, whether or not it may come yet, and the best estimate with
    /// its time.
    fn collapse(&self, r: &Report) -> Option<(Restart, (u64, Instant))> {
        let (rtt, loss) = (r.rtt?, r.loss?);
        let best = self
            .samples
            .iter()
            .filter(|s| r.now.saturating_duration_since(s.at) <= BEST_FOR)
            .filter_map(|s| Some((s.estimate?, s.at)))
            .max()?;
        let rtt_min = self.rtt_min()?;
        let fell = |from: u64| r.estimate.saturating_mul(COLLAPSE) < from;
        let healthy = loss < MAX_LOSS && !is_queued(rtt, rtt_min);
        (fell(best.0) && fell(r.ceiling) && healthy).then_some((
            Restart {
                estimate: r.estimate,
                best: best.0,
                rtt,
                rtt_min,
                loss,
                wait: self.wait,
                at: r.now,
            },
            best,
        ))
    }

    /// Whether the host gets the `average` str0m reports now: not while it gets the raw one, which the
    /// first average after [`RAW_FOR`] ends.
    pub fn takes_average(&mut self, average: u64) -> bool {
        if self.raw_until.is_some() && !self.raw_done {
            return false;
        }
        self.raw_until = None;
        self.given = average;
        true
    }

    /// The best estimate and when it was, if the connection's last one had collapsed without the
    /// link confirming it; for [`start_estimate`].
    pub fn unconfirmed_best(&self) -> Option<(u64, Instant)> {
        self.unconfirmed
    }
}

/// What a new connection's estimate builds on, from the last one's estimate `kept`, its best if
/// `kept` is an [unconfirmed collapse](Recover::unconfirmed_best), and what a connection starts from
/// when nothing is known.
///
/// Half of the best at most, and half of the usual start, so it asks less of the link than a first
/// connection does. That is enough: the start-up probes go at 3 and 6 times it.
pub fn start_estimate(kept: u64, best: Option<u64>, fresh: u64) -> u64 {
    match best {
        Some(best) if kept.saturating_mul(COLLAPSE) < best => kept.max(best.min(fresh) / 2),
        _ => kept,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 10_000_000;
    const CEILING: u64 = 27_166_666;
    const GOOD: u64 = 25_000_000;
    const LOW: u64 = 600_000;
    const RTT: Duration = Duration::from_millis(60);

    /// Feeds reports one second apart.
    struct Link {
        recover: Recover,
        now: Instant,
        rtt: Option<Duration>,
        loss: Option<f32>,
        ceiling: u64,
        path: Option<(Protocol, SocketAddr)>,
        packets: u64,
        heard: bool,
        /// The estimate the host has.
        host: u64,
    }

    impl Link {
        fn new() -> Self {
            Self {
                recover: Recover::with_enabled(START, true),
                now: Instant::now(),
                rtt: Some(RTT),
                loss: Some(0.0),
                ceiling: CEILING,
                path: Some((Protocol::Udp, "192.0.2.1:5000".parse().unwrap())),
                packets: 2000,
                heard: true,
                host: START,
            }
        }

        /// str0m reports an average; whether the host gets it.
        fn average(&mut self, average: u64) -> bool {
            let takes = self.recover.takes_average(average);
            if takes {
                self.host = average;
            }
            takes
        }

        /// One that has carried [`GOOD`] for 10 s.
        fn settled() -> Self {
            let mut link = Self::new();
            assert_eq!(link.restarts(GOOD, 10), []);
            assert!(link.average(GOOD));
            link
        }

        fn report(&mut self, estimate: u64) -> Verdict {
            self.now += Duration::from_secs(1);
            let verdict = self.recover.report(&Report {
                estimate,
                rtt: self.rtt,
                loss: self.loss,
                packets: self.packets,
                heard: self.heard,
                ceiling: self.ceiling,
                path: self.path,
                now: self.now,
            });
            self.host = verdict.target.unwrap_or(self.host);
            verdict
        }

        /// The reports, counted from 0, that brought a restart.
        fn restarts(&mut self, estimate: u64, reports: u32) -> Vec<u32> {
            (0..reports)
                .filter(|_| self.report(estimate).restart.is_some())
                .collect()
        }
    }

    /// 300 kb/s after 134 is more than twice as much, but it is what the restart itself set.
    #[test]
    fn an_estimate_that_stays_where_the_restart_put_it_is_unanswered() {
        for (before, after, result, wait) in [
            (134_000, 300_000, "unanswered", FIRST_WAIT),
            (134_000, 301_000, "recovered", FIRST_WAIT),
            (800_000, 400_000, "unanswered", FIRST_WAIT * 2),
            (800_000, 700_000, "still_low", FIRST_WAIT * 2),
        ] {
            let mut link = Link::settled();
            assert_eq!(link.restarts(before, 1), [0]);
            assert_eq!(link.report(after).judged, None);
            let judged = link.report(after).judged.unwrap();
            assert_eq!(judged.result(), result, "{before} {after}");
            // The word changes nothing about when the next one may come.
            assert_eq!(link.recover.wait, wait, "{before} {after}");
        }
    }

    #[test]
    fn only_old_turns_restarts_off() {
        for value in [None, Some(""), Some("new"), Some("1")] {
            assert!(restarts_from_switch(value), "{value:?}");
        }
        for value in ["old", " OLD "] {
            assert!(!restarts_from_switch(Some(value)), "{value:?}");
        }
        let mut link = Link::settled();
        link.recover = Recover::with_enabled(START, false);
        link.restarts(GOOD, 10);
        assert_eq!(link.restarts(LOW, 20), []);
        assert_eq!(link.recover.unconfirmed_best(), None);
        assert_eq!(link.report(LOW), Verdict::default());
        assert!(link.average(GOOD));
    }

    #[test]
    fn a_collapse_the_link_denies_restarts_at_once() {
        let mut link = Link::settled();
        link.rtt = Some(RTT + Duration::from_millis(30));
        link.loss = Some(0.019);
        let restart = link.report(LOW).restart.unwrap();
        assert_eq!((restart.estimate, restart.best), (LOW, GOOD));
        assert_eq!((restart.rtt_min, restart.wait), (RTT, FIRST_WAIT));
        assert_eq!(restart.start_bps(), 300_000);
        let higher = Restart {
            estimate: 4_000_000,
            ..restart
        };
        assert_eq!(higher.start_bps(), 2_000_000);
    }

    #[test]
    fn a_collapse_the_link_confirms_does_not() {
        for (rtt, loss) in [
            (Some(RTT + Duration::from_millis(31)), Some(0.0)),
            (Some(RTT), Some(0.02)),
            // No feedback: the round trip is an old one.
            (Some(RTT), None),
            (None, Some(0.0)),
        ] {
            let mut link = Link::settled();
            (link.rtt, link.loss) = (rtt, loss);
            assert_eq!(link.restarts(LOW, 59), [], "{rtt:?} {loss:?}");
            assert_eq!(link.recover.unconfirmed_best(), None);
        }
    }

    #[test]
    fn a_long_round_trip_may_vary_more() {
        let mut link = Link::new();
        link.rtt = Some(Duration::from_millis(200));
        link.restarts(GOOD, 10);
        link.rtt = Some(Duration::from_millis(300));
        assert_eq!(link.restarts(LOW, 1), [0]);
    }

    #[test]
    fn half_of_the_best_or_of_the_ceiling_is_no_collapse() {
        let mut link = Link::settled();
        assert_eq!(link.restarts(GOOD / 2, 20), []);
        // A best far above the ceiling, as when the setting was lowered or a second monitor closed.
        let mut link = Link::new();
        link.restarts(100_000_000, 10);
        assert_eq!(link.restarts(CEILING / 2 + 1, 20), []);
        // A second monitor doubles the ceiling, and the estimate is not there yet.
        let mut link = Link::new();
        link.restarts(12_000_000, 10);
        link.ceiling = 2 * CEILING;
        assert_eq!(link.restarts(12_000_000, 20), []);
    }

    #[test]
    fn the_start_up_phase_is_left_alone() {
        // The start was a guess, and the link is slower.
        let mut link = Link::new();
        assert_eq!(link.restarts(START, 2), []);
        assert_eq!(link.restarts(2_000_000, 60), []);
        // The start-up probes had measured more, but it waits until they are over.
        let mut link = Link::new();
        assert_eq!(link.restarts(GOOD, 1), []);
        assert_eq!(link.restarts(LOW, 4), [3]);
    }

    #[test]
    fn an_old_best_no_longer_counts() {
        // The link got slower for good: nothing to go back to after a minute.
        let mut link = Link::settled();
        link.loss = Some(0.5);
        link.restarts(LOW, 60);
        link.loss = Some(0.0);
        assert_eq!(link.restarts(LOW, 20), []);
    }

    /// The seconds between restarts that lead nowhere, then what a good one changes.
    #[test]
    fn the_wait_doubles_while_restarts_fail_and_goes_back_after_a_good_one() {
        let mut link = Link::settled();
        let mut at = Vec::new();
        for second in 0..260 {
            // Something to go back to, all the while.
            let best_at = link.now;
            link.recover.samples.push_back(Sample {
                at: best_at,
                estimate: Some(GOOD),
                rtt: None,
            });
            if link.report(LOW).restart.is_some() {
                at.push(second);
            }
        }
        // The first is judged after 2 s, so the second already waits longer.
        assert_eq!(at, [0, 8, 24, 56, 120, 184, 248]);

        link.report(GOOD);
        let judged = link.report(GOOD);
        assert_eq!(judged.judged, None, "it was judged 9 s ago");
        link.restarts(GOOD, 64);
        assert!(link.report(LOW).restart.is_some());
        assert_eq!(link.report(LOW * 2).judged, None);
        let judged = link.report(LOW * 2).judged.unwrap();
        assert!(judged.doubled && judged.estimate == LOW * 2);
        assert_eq!(link.restarts(LOW, 10), [1, 9], "4 s after the good one");
    }

    #[test]
    fn a_probe_that_overstated_the_link_is_a_failure() {
        let mut link = Link::settled();
        assert!(link.report(LOW).restart.is_some());
        link.report(LOW * 10);
        assert!(!link.report(LOW).judged.unwrap().doubled);
        assert_eq!(link.recover.wait, FIRST_WAIT * 2);
    }

    #[test]
    fn stats_that_stop_and_come_back_do_not_restart_on_old_figures() {
        let mut link = Link::settled();
        assert!(link.report(LOW).restart.is_some());
        link.now += Duration::from_secs(300);
        let verdict = link.report(LOW);
        assert!(!verdict.judged.unwrap().doubled);
        assert_eq!(verdict.restart, None, "the best is 5 min old");
    }

    #[test]
    fn another_network_starts_over() {
        let mut link = Link::settled();
        link.path = Some((Protocol::Udp, "198.51.100.7:6000".parse().unwrap()));
        link.rtt = Some(RTT * 3);
        assert_eq!(link.restarts(LOW, 30), [], "the best was the old network's");
        link.restarts(GOOD, 1);
        assert_eq!(link.restarts(LOW, 1), [0], "so was the round trip");

        let mut link = Link::settled();
        link.recover.connected();
        assert_eq!(link.restarts(LOW, 30), []);

        // A report without a path is no change.
        let mut link = Link::settled();
        let path = link.path.take();
        link.restarts(GOOD, 1);
        link.path = path;
        assert_eq!(link.restarts(LOW, 1), [0]);
    }

    #[test]
    fn a_restart_cut_off_by_the_connection_is_reported_once() {
        let mut link = Link::settled();
        let restart = link.report(LOW).restart;
        assert_eq!(link.recover.disconnected(), restart);
        assert_eq!(link.recover.disconnected(), None);
        assert_eq!(link.report(LOW).judged, None);
    }

    #[test]
    fn the_host_gets_the_raw_estimate_until_an_average_after_four_seconds() {
        let mut link = Link::settled();
        assert_eq!(link.report(GOOD).target, None);
        // The host is far above it, so it must know at once.
        assert_eq!(link.report(LOW).target, Some(LOW));
        for _ in 0..3 {
            assert_eq!(link.report(GOOD).target, Some(GOOD));
            assert!(!link.average(GOOD));
        }
        // No average comes, so the raw one goes on.
        assert_eq!(link.report(GOOD).target, Some(GOOD));
        assert_eq!(link.report(GOOD).target, Some(GOOD));
        assert!(link.average(GOOD));
        assert_eq!(link.report(GOOD).target, None);
    }

    #[test]
    fn a_host_that_already_has_the_low_estimate_waits_for_the_probes() {
        let mut link = Link::settled();
        assert!(link.average(LOW));
        let verdict = link.report(LOW);
        assert!(verdict.restart.is_some());
        assert_eq!(verdict.target, None);
        assert_eq!(link.report(GOOD).target, Some(GOOD));
    }

    #[test]
    fn a_queue_that_does_not_drain_is_no_healthy_link() {
        // At the lowest rate the sound alone fills the link, and the round trip creeps up, then stands.
        let mut link = Link::settled();
        for rtt in (300..500).step_by(10).chain([500; 80]) {
            link.rtt = Some(Duration::from_millis(rtt));
            assert_eq!(link.report(LOW).restart, None, "{rtt}");
        }
    }

    #[test]
    fn a_new_connection_gives_the_host_the_estimate() {
        let mut link = Link::settled();
        link.report(LOW);
        link.recover.connected();
        assert_eq!(link.report(LOW * 3 / 2).target, Some(LOW * 3 / 2));
    }

    #[test]
    fn a_blind_estimator_is_slowed_down_until_it_sees() {
        let mut link = Link::settled();
        (link.rtt, link.loss) = (None, None);
        assert_eq!(link.report(GOOD).slow_down, None);
        let verdict = link.report(GOOD);
        assert_eq!(verdict.slow_down, Some(GOOD / 4));
        assert_eq!(link.host, GOOD / 4);
        assert_eq!(link.report(GOOD / 4).slow_down, None);
        assert_eq!(link.report(GOOD / 4).slow_down, Some(GOOD / 16));
        // It sees again, and the host follows the probes up.
        (link.rtt, link.loss) = (Some(RTT), Some(0.0));
        assert_eq!(link.report(GOOD / 2).slow_down, None);
        assert_eq!(link.host, GOOD / 2);
        // Never under the least it starts from.
        (link.rtt, link.loss) = (None, None);
        link.report(900_000);
        assert_eq!(link.report(900_000).slow_down, Some(MIN_START_BPS));
        for _ in 0..4 {
            assert_eq!(link.report(MIN_START_BPS).slow_down, None);
        }
        // Before the first feedback of a connection there is nothing to conclude.
        let mut link = Link::new();
        (link.rtt, link.loss) = (None, None);
        for _ in 0..10 {
            assert_eq!(link.report(GOOD).slow_down, None);
        }
    }

    #[test]
    fn a_missing_round_trip_alone_does_not_make_it_blind() {
        // The network is gone: nothing is heard. A link that is just fast: 1000 packets are 120 ms.
        for (heard, packets) in [(false, 2000), (true, 8300)] {
            let mut link = Link::settled();
            (link.rtt, link.loss) = (None, None);
            (link.heard, link.packets) = (heard, packets);
            for _ in 0..30 {
                assert_eq!(link.report(GOOD), Verdict::default(), "{packets}");
            }
            assert!(link.average(GOOD), "the next connection starts from it");
        }
    }

    #[test]
    fn the_best_is_kept_only_for_an_unconfirmed_collapse() {
        let mut link = Link::settled();
        let best_at = link.now;
        assert_eq!(link.recover.unconfirmed_best(), None);
        link.report(LOW);
        assert_eq!(link.recover.unconfirmed_best(), Some((GOOD, best_at)));
        // The link goes silent, as it does when a connection dies.
        link.loss = None;
        link.restarts(LOW, 5);
        assert_eq!(link.recover.unconfirmed_best(), Some((GOOD, best_at)));
        link.loss = Some(0.1);
        link.report(LOW);
        assert_eq!(link.recover.unconfirmed_best(), None);
    }

    /// The host goes by what it was given last, and an estimator that starts lower than its video
    /// would let the first frames dam up.
    #[test]
    fn a_reconnect_starts_from_what_the_host_was_given_last() {
        let start = |link: &Link| {
            let best = link.recover.unconfirmed_best().map(|(bps, _)| bps);
            start_estimate(link.host, best, START)
        };
        // An outage: nothing is heard, and nothing changes.
        let mut link = Link::settled();
        (link.rtt, link.loss, link.heard) = (None, None, false);
        link.restarts(GOOD, 10);
        assert_eq!((start(&link), link.host), (GOOD, GOOD));
        // A blind slow-down, also when it follows a restart that the queue proves wrong.
        for before in [GOOD, LOW] {
            let mut link = Link::settled();
            link.report(before);
            (link.rtt, link.loss) = (None, None);
            link.report(GOOD);
            assert_eq!(link.report(GOOD).slow_down, Some(GOOD / 4));
            link.report(GOOD / 4);
            assert_eq!(link.report(GOOD / 4).slow_down, Some(GOOD / 16));
            assert_eq!((start(&link), link.host), (GOOD / 16, GOOD / 16));
        }
        // With `WS_G50_RESTART=old` the last average, whatever happens.
        let mut link = Link::new();
        link.recover = Recover::with_enabled(START, false);
        link.restarts(GOOD, 10);
        link.average(LOW);
        link.restarts(LOW, 5);
        (link.rtt, link.loss) = (None, None);
        link.restarts(LOW, 5);
        assert_eq!((start(&link), link.host), (LOW, LOW));
    }

    #[test]
    fn a_reconnect_starts_from_a_collapsed_estimate_only_if_it_was_real() {
        // Confirmed, or no collapse.
        assert_eq!(start_estimate(LOW, None, START), LOW);
        assert_eq!(start_estimate(GOOD, None, START), GOOD);
        assert_eq!(start_estimate(GOOD, Some(GOOD), START), GOOD);
        // Never more than half of a first connection's start, or of what the link had carried.
        assert_eq!(start_estimate(LOW, Some(100_000_000), START), START / 2);
        assert_eq!(start_estimate(LOW, Some(3_000_000), START), 1_500_000);
        // It never lowers the estimate.
        assert_eq!(start_estimate(8_000_000, Some(GOOD), START), 8_000_000);
    }
}
