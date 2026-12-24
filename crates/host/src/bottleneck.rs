//! Tells which end of the stream is the bottleneck, and relieves it.
//!
//! # One history of steps up (GOAL-50 C7)
//!
//! Two controllers choose the picture's size: [`AutoScale`] from the bitrate and [`Bottleneck`]
//! from the encoder and the browser's decoder. The smaller size wins. Each waits twice as long
//! before its next step up when a step down comes soon after one, but each used to know only its
//! own steps up, so a size that one brought back and the other had to take away counted for
//! neither.
//!
//! The case that repeats without end: a decoder too slow for the full size, on a link that keeps
//! falling and recovering. While the link is slow the picture is small for the bitrate's sake, the
//! decoder is comfortable and `Bottleneck` lets go, which changes nothing on screen yet. The link
//! recovers, `AutoScale` climbs back to the full size about a minute later, and the decoder falls
//! behind at once. By then `Bottleneck`'s own step up is past [`FLAP_WINDOW`], so it never waits
//! longer and the picture grows and shrinks again with every recovery of the link. So both hear of
//! every step up that made the picture larger ([`share_step_up`]). The waits stay separate, since
//! a link and a decoder recover at different speeds.
//!
//! A step up that the other controller masks is not passed on: that size was not tried.
//!
//! `Bottleneck` counts a step up it was only told of for [`TOLD_FLAP_WINDOW`], not for the whole
//! [`FLAP_WINDOW`]. A decoder too slow for a size shows it within seconds, while a link that dips
//! every minute and a half often has a step up of `AutoScale` in the last minute. A dip the host
//! doesn't see reads as a slow decoder, so with the long window each one doubled the wait of a
//! viewer whose decoder is fast, until the wait was longer than the time between two dips and the
//! picture stayed at the smallest size.
//!
//! **Measurement switch:** `WS_G50_FLAP=old` (read once) keeps the two histories apart, as before.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ws_proto::{BottleneckReport, ClientStats, Limiter};

use crate::scale::{self, AutoScale};

/// Seconds judged together.
const WINDOW: usize = 5;
/// This many of them must agree on a limiter.
const NEEDED: usize = 3;
/// Least time between two steps down.
const COOLDOWN: Duration = Duration::from_secs(6);
/// Quiet for this long before a step back up.
const RELIEF_AFTER: Duration = Duration::from_secs(25);
/// The longest that doubling makes it.
const MAX_RELIEF_AFTER: Duration = Duration::from_secs(200);
/// A limiter back this soon after a step up means the size didn't hold.
const FLAP_WINDOW: Duration = Duration::from_secs(60);
/// The same for a step up that [`AutoScale`] made (see the module docs): the [`NEEDED`] seconds, and
/// room for the pipeline to restart at the new size and for the browser's report to arrive.
const TOLD_FLAP_WINDOW: Duration = Duration::from_secs(8);
/// Browser reports older than this are ignored.
pub(crate) const CLIENT_STATS_TTL: Duration = Duration::from_secs(3);
/// Encode (capture to encoded) over this many frame times is too slow.
const ENCODE_LIMIT: f32 = 1.5;
/// Decode over this share of a frame time is too slow.
const DECODE_LIMIT: f32 = 0.8;
/// A step up is tried only if the figure, scaled by the pixels the larger size adds, stays under
/// this share of its limit.
const RELIEF_MARGIN: f32 = 0.8;
/// Packet loss above this is the network's.
const LOSS_LIMIT: f32 = 0.02;

/// Whether the two controllers share their steps up: yes unless the measurement switch
/// `WS_G50_FLAP=old` is set (see the module docs). Read once per process.
pub(crate) fn steps_up_shared() -> bool {
    static SHARED: OnceLock<bool> = OnceLock::new();
    *SHARED.get_or_init(|| {
        let shared = shared_from_switch(std::env::var("WS_G50_FLAP").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_FLAP old={}", !shared);
        shared
    })
}

/// What [`steps_up_shared`] says for a value of the switch; anything but `old` is the default.
fn shared_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// Tells both controllers when one of them made the picture larger: `before` and `after` are the
/// scale steps streamed at, both controllers taken together.
pub(crate) fn share_step_up(
    now: Instant,
    before: usize,
    after: usize,
    autoscale: &mut AutoScale,
    bottleneck: &mut Bottleneck,
) {
    if after < before {
        autoscale.picture_grew(now);
        bottleneck.picture_grew(now);
    }
}

/// The host's side over the last second.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostSample {
    /// The frame rate asked for.
    pub fps_target: u32,
    /// Frames handed to the network per second.
    pub fps: f32,
    /// Into the encoder to encoded, averaged: not the time the pacer held the image first.
    pub encode_ms: f32,
    /// Frames dropped for lateness or the queue, or packets the socket refused.
    pub dropped: u32,
    pub loss: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Ok,
    Limited(Limiter),
}

/// What [`Bottleneck::update`] decided.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Outcome {
    /// Set when the encode size should change, to the new extra step.
    pub step: Option<usize>,
    /// Set when what the browser is told changed.
    pub report: Option<BottleneckReport>,
}

#[derive(Debug, Default)]
pub(crate) struct Bottleneck {
    /// Extra scale steps on top of the bitrate's ([`scale::AutoScale`]).
    step: usize,
    history: VecDeque<Verdict>,
    /// The last second's figures, for judging whether a larger size would hold.
    last_encode_ms: f32,
    last_decode_ms: f32,
    last_step_change: Option<Instant>,
    quiet_since: Option<Instant>,
    /// Its own last step up.
    last_relief: Option<Instant>,
    /// When the picture last grew, whichever controller let it ([`Self::picture_grew`]).
    last_growth: Option<Instant>,
    relief_after: Option<Duration>,
    current: Limiter,
    /// What the last step down was for.
    relief_cause: Limiter,
    /// Last report sent, to send changes only.
    sent: Option<(Limiter, usize)>,
    detail: String,
}

fn judge(host: &HostSample, client: Option<&ClientStats>) -> (Verdict, String) {
    let budget = 1000.0 / host.fps_target.max(1) as f32;
    let network = host.dropped > 0 || host.loss.is_some_and(|l| l > LOSS_LIMIT);
    if network {
        let what = match host.loss {
            Some(l) if l > LOSS_LIMIT => format!("{:.1}% of packets lost", l * 100.0),
            _ => format!("{} frame(s) dropped, the link fell behind", host.dropped),
        };
        return (Verdict::Limited(Limiter::Network), what);
    }
    if host.encode_ms > ENCODE_LIMIT * budget {
        return (
            Verdict::Limited(Limiter::HostEncode),
            format!(
                "host encode takes {:.1} ms (a frame is {:.1} ms)",
                host.encode_ms, budget
            ),
        );
    }
    if let Some(c) = client.filter(|c| !c.hidden) {
        if let Some(d) = c.decode_ms.filter(|d| *d > DECODE_LIMIT * budget) {
            return (
                Verdict::Limited(Limiter::ClientDecode),
                format!("browser decode takes {d:.1} ms (a frame is {budget:.1} ms)"),
            );
        }
        let behind = host.fps >= 15.0 && c.fps >= 1.0 && c.fps < 0.7 * host.fps;
        let stalled = c.fps < 1.0;
        if !stalled && (c.dropped > 0 || c.freezes > 0 || behind) {
            return (
                Verdict::Limited(Limiter::ClientDecode),
                format!(
                    "browser shows {:.0} of {:.0} fps ({} dropped)",
                    c.fps, host.fps, c.dropped
                ),
            );
        }
    }
    (Verdict::Ok, String::new())
}

impl Bottleneck {
    pub(crate) fn step(&self) -> usize {
        self.step
    }

    /// The picture grew, whichever controller let it: a limiter back within [`TOLD_FLAP_WINDOW`]
    /// means the larger size didn't hold (see [`share_step_up`]).
    fn picture_grew(&mut self, now: Instant) {
        self.last_growth = Some(now);
    }

    /// Whether a limiter at `now` comes so soon after a step up that the larger size didn't hold.
    fn flapped(&self, now: Instant) -> bool {
        let within = |at: Option<Instant>, window: Duration| {
            at.is_some_and(|t| now.saturating_duration_since(t) < window)
        };
        within(self.last_relief, FLAP_WINDOW) || within(self.last_growth, TOLD_FLAP_WINDOW)
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Takes the last second's figures.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        now: Instant,
        host: HostSample,
        client: Option<&ClientStats>,
        width: u32,
        height: u32,
        min_percent: u8,
        auto_step: usize,
    ) -> Outcome {
        let (verdict, detail) = judge(&host, client);
        let silent = client.is_some_and(|c| c.hidden) && verdict == Verdict::Ok;
        if !silent {
            self.history.push_back(verdict);
            while self.history.len() > WINDOW {
                self.history.pop_front();
            }
        }
        if verdict == Verdict::Ok {
            if let Some(c) = client.filter(|c| !c.hidden) {
                self.last_decode_ms = c.decode_ms.unwrap_or(0.0);
            }
            self.last_encode_ms = host.encode_ms;
        }
        let limited = |l: Limiter| {
            self.history
                .iter()
                .filter(|v| **v == Verdict::Limited(l))
                .count()
        };
        let current = [Limiter::HostEncode, Limiter::ClientDecode, Limiter::Network]
            .into_iter()
            .find(|l| limited(*l) >= NEEDED)
            .unwrap_or(Limiter::None);
        if current != Limiter::None {
            self.detail = detail;
        } else {
            self.detail.clear();
        }
        self.current = current;

        let last = scale::clamp_step(usize::MAX, width, height, min_percent);
        let mut changed = None;
        let cooled = self
            .last_step_change
            .is_none_or(|t| now.saturating_duration_since(t) >= COOLDOWN);
        match current {
            Limiter::HostEncode | Limiter::ClientDecode => {
                self.quiet_since = None;
                let at = self.step.max(auto_step);
                if cooled && at < last {
                    if self.flapped(now) {
                        let wait = self.relief_after.unwrap_or(RELIEF_AFTER) * 2;
                        self.relief_after = Some(wait.min(MAX_RELIEF_AFTER));
                    }
                    self.step = at + 1;
                    self.relief_cause = current;
                    changed = Some(self.step);
                    self.stepped(now);
                }
            }
            Limiter::Network => self.quiet_since = None,
            Limiter::None => {
                let quiet = *self.quiet_since.get_or_insert(now);
                let after = self.relief_after.unwrap_or(RELIEF_AFTER);
                if self.step > 0 && cooled && now.saturating_duration_since(quiet) >= after {
                    let (w0, h0) = scale::size(width, height, self.step);
                    let (w1, h1) = scale::size(width, height, self.step - 1);
                    let grow = (f64::from(w1) * f64::from(h1) / (f64::from(w0) * f64::from(h0)))
                        .sqrt() as f32;
                    let budget = 1000.0 / host.fps_target.max(1) as f32;
                    let holds = self.last_encode_ms * grow < ENCODE_LIMIT * RELIEF_MARGIN * budget
                        && self.last_decode_ms * grow < DECODE_LIMIT * RELIEF_MARGIN * budget;
                    if holds {
                        self.step -= 1;
                        if self.step == 0 {
                            self.relief_cause = Limiter::None;
                        }
                        self.last_relief = Some(now);
                        changed = Some(self.step);
                        self.stepped(now);
                    }
                }
            }
        }
        let report = self.report(width, height, auto_step);
        Outcome {
            step: changed,
            report,
        }
    }

    fn stepped(&mut self, now: Instant) {
        self.last_step_change = Some(now);
        self.history.clear();
        self.quiet_since = None;
    }

    fn report(&mut self, width: u32, height: u32, auto_step: usize) -> Option<BottleneckReport> {
        let key = (self.current, self.step.max(auto_step));
        if self.sent == Some(key) || (self.sent.is_none() && key == (Limiter::None, 0)) {
            return None;
        }
        self.sent = Some(key);
        let (w, _) = scale::size(width, height, key.1);
        Some(BottleneckReport {
            limiter: self.current,
            detail: self.detail.clone(),
            scale_percent: (u64::from(w) * 100 / u64::from(width.max(1))) as u32,
            relieving: self.step > 0,
            relieving_for: if self.step > 0 {
                self.relief_cause
            } else {
                Limiter::None
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 2560;
    const H: u32 = 1440;

    fn host(encode_ms: f32) -> HostSample {
        HostSample {
            fps_target: 60,
            fps: 60.0,
            encode_ms,
            dropped: 0,
            loss: None,
        }
    }

    fn client(decode_ms: f32) -> ClientStats {
        ClientStats {
            fps: 60.0,
            decode_ms: Some(decode_ms),
            dropped: 0,
            freezes: 0,
            hidden: false,
            audio: None,
        }
    }

    struct Run {
        b: Bottleneck,
        t: Instant,
    }

    impl Run {
        fn new() -> Self {
            Self {
                b: Bottleneck::default(),
                t: Instant::now(),
            }
        }

        fn second(&mut self, h: HostSample, c: Option<ClientStats>) -> Outcome {
            self.t += Duration::from_secs(1);
            self.b.update(self.t, h, c.as_ref(), W, H, 0, 0)
        }

        fn seconds(&mut self, n: usize, h: HostSample, c: Option<ClientStats>) -> Vec<Outcome> {
            (0..n).map(|_| self.second(h, c.clone())).collect()
        }
    }

    fn steps(o: &[Outcome]) -> Vec<usize> {
        o.iter().filter_map(|o| o.step).collect()
    }

    #[test]
    fn a_healthy_stream_changes_nothing() {
        let mut r = Run::new();
        let o = r.seconds(60, host(8.0), Some(client(4.0)));
        assert!(steps(&o).is_empty());
        assert!(o.iter().all(|o| o.report.is_none()));
    }

    #[test]
    fn a_slow_host_encoder_shrinks_the_picture() {
        let mut r = Run::new();
        let o = r.seconds(4, host(40.0), Some(client(4.0)));
        assert_eq!(steps(&o), vec![1]);
        let rep = o.iter().find_map(|o| o.report.clone()).unwrap();
        assert_eq!(rep.limiter, Limiter::HostEncode);
        assert!(rep.relieving);
        assert_eq!(rep.scale_percent, 75);
    }

    #[test]
    fn a_slow_browser_decoder_shrinks_the_picture() {
        let mut r = Run::new();
        let o = r.seconds(4, host(8.0), Some(client(15.0)));
        assert_eq!(steps(&o), vec![1]);
        let rep = o.iter().find_map(|o| o.report.clone()).unwrap();
        assert_eq!(rep.limiter, Limiter::ClientDecode);
    }

    #[test]
    fn a_browser_showing_too_few_frames_is_its_own_limit() {
        let mut r = Run::new();
        let mut c = client(6.0);
        c.fps = 30.0;
        let o = r.seconds(4, host(8.0), Some(c));
        assert_eq!(steps(&o), vec![1]);
    }

    #[test]
    fn network_trouble_is_reported_but_not_acted_on() {
        let mut r = Run::new();
        let mut h = host(8.0);
        h.dropped = 3;
        let o = r.seconds(8, h, Some(client(4.0)));
        assert!(steps(&o).is_empty());
        let rep = o.iter().find_map(|o| o.report.clone()).unwrap();
        assert_eq!(rep.limiter, Limiter::Network);
        assert!(!rep.relieving);
    }

    #[test]
    fn dropped_frames_do_not_blame_the_decoder() {
        let mut r = Run::new();
        let mut h = host(8.0);
        h.loss = Some(0.05);
        let mut c = client(4.0);
        c.fps = 20.0;
        c.dropped = 2;
        let o = r.seconds(8, h, Some(c));
        assert!(steps(&o).is_empty());
    }

    #[test]
    fn one_hitch_does_nothing() {
        let mut r = Run::new();
        r.seconds(10, host(8.0), Some(client(4.0)));
        let o = r.second(host(50.0), Some(client(4.0)));
        assert_eq!(o.step, None);
        let o = r.seconds(10, host(8.0), Some(client(4.0)));
        assert!(steps(&o).is_empty());
    }

    #[test]
    fn a_background_tab_is_ignored() {
        let mut r = Run::new();
        let mut c = client(30.0);
        c.hidden = true;
        c.fps = 1.0;
        let o = r.seconds(20, host(8.0), Some(c));
        assert!(steps(&o).is_empty());
    }

    #[test]
    fn steps_down_again_only_after_the_cooldown() {
        let mut r = Run::new();
        let o = r.seconds(30, host(40.0), Some(client(4.0)));
        let n = steps(&o);
        assert_eq!(n[0], 1);
        assert!(n.len() >= 2 && n.len() <= 4, "{n:?}");
        assert_eq!(*n.last().unwrap(), n.len());
    }

    #[test]
    fn never_below_the_browsers_floor() {
        let mut r = Run::new();
        r.t += Duration::from_secs(1);
        let mut max = 0;
        for _ in 0..60 {
            r.t += Duration::from_secs(1);
            let o =
                r.b.update(r.t, host(40.0), Some(&client(4.0)), W, H, 100, 0);
            max = max.max(o.step.unwrap_or(0));
        }
        assert_eq!(max, 0, "floor of 100% is automatic scaling off");
    }

    #[test]
    fn steps_back_up_after_a_quiet_stretch_when_it_would_hold() {
        let mut r = Run::new();
        r.seconds(4, host(40.0), Some(client(4.0)));
        assert_eq!(r.b.step(), 1);
        // At the smaller size the stream is comfortable.
        let o = r.seconds(40, host(10.0), Some(client(3.0)));
        assert_eq!(steps(&o), vec![0]);
        assert_eq!(r.b.step(), 0);
    }

    #[test]
    fn does_not_step_back_up_when_the_larger_size_would_not_hold() {
        let mut r = Run::new();
        r.seconds(4, host(40.0), Some(client(4.0)));
        let o = r.seconds(120, host(22.0), Some(client(4.0)));
        assert!(steps(&o).is_empty());
        assert_eq!(r.b.step(), 1);
    }

    #[test]
    fn a_size_that_did_not_hold_waits_longer_next_time() {
        let mut r = Run::new();
        r.seconds(4, host(40.0), Some(client(4.0)));
        let o = r.seconds(40, host(10.0), Some(client(3.0)));
        assert_eq!(steps(&o), vec![0]);
        // Trouble returns right away.
        let o = r.seconds(3, host(40.0), Some(client(4.0)));
        assert_eq!(steps(&o), vec![1]);
        let o = r.seconds(35, host(10.0), Some(client(3.0)));
        assert!(steps(&o).is_empty());
        let o = r.seconds(40, host(10.0), Some(client(3.0)));
        assert_eq!(steps(&o), vec![0]);
    }

    #[test]
    fn software_decode_that_scales_slowly_comes_back_to_native() {
        let mut r = Run::new();
        r.seconds(30, host(8.0), Some(client(14.0)));
        assert!(r.b.step() >= 2);
        for _ in 0..400 {
            let decode = match r.b.step() {
                0 => 8.0,
                1 => 7.0,
                _ => 5.5,
            };
            r.second(host(8.0), Some(client(decode)));
        }
        assert_eq!(r.b.step(), 0);
    }

    #[test]
    fn the_report_says_what_the_size_is_held_down_for() {
        let mut r = Run::new();
        let mut reports: Vec<BottleneckReport> = Vec::new();
        for _ in 0..4 {
            reports.extend(r.second(host(8.0), Some(client(15.0))).report);
        }
        assert_eq!(reports[0].limiter, Limiter::ClientDecode);
        assert_eq!(reports[0].relieving_for, Limiter::ClientDecode);
        for _ in 0..8 {
            reports.extend(r.second(host(8.0), Some(client(3.0))).report);
        }
        let rep = reports.last().unwrap();
        assert_eq!(rep.limiter, Limiter::None);
        assert!(rep.relieving);
        assert_eq!(rep.relieving_for, Limiter::ClientDecode);
    }

    #[test]
    fn steps_up_are_shared_unless_the_switch_says_old() {
        for value in [None, Some(""), Some("new"), Some("0")] {
            assert!(shared_from_switch(value), "{value:?}");
        }
        for value in ["old", " OLD "] {
            assert!(!shared_from_switch(Some(value)), "{value:?}");
        }
    }

    /// How the stream arrives in [`simulate`].
    #[derive(Clone, Copy)]
    struct Viewer {
        /// Decode time of a full-size frame; a smaller one takes its share of the pixels.
        full_decode_ms: f32,
        /// For [`FALL`] seconds after the link falls the browser falls behind and the host drops
        /// nothing, which reads as a slow decoder. Otherwise the host drops frames then.
        falls_unseen: bool,
    }

    /// Seconds that a fall of the link disturbs the stream.
    const FALL: u64 = 3;

    /// Runs both controllers at 60 fps over a link of `link(second)` Mb/s, as `Media` does once a
    /// second, and returns each change of the streamed step with its second. The estimate follows
    /// the link at once: a real one rises more slowly, which only makes steps up rarer.
    fn simulate(
        shared: bool,
        (width, height): (u32, u32),
        seconds: u64,
        viewer: Viewer,
        link: impl Fn(u64) -> u32,
    ) -> Vec<(u64, usize)> {
        let start = Instant::now();
        let mut auto = AutoScale::default();
        let mut b = Bottleneck::default();
        let streamed = |auto: &AutoScale, b: &Bottleneck| {
            scale::clamp_step(auto.step().max(b.step()), width, height, 0)
        };
        let pixels = |step: usize| {
            let (w, h) = scale::size(width, height, step);
            w as f32 * h as f32
        };
        let mut fell = None;
        let mut steps = Vec::new();
        for i in 0..seconds {
            let now = start + Duration::from_secs(i);
            if i > 0 && link(i) < link(i - 1) {
                fell = Some(i);
            }
            let falling = fell.is_some_and(|f| i < f + FALL);
            let before = streamed(&auto, &b);

            let kbps = (link(i) * 750).min(20_000);
            let load = scale::Load {
                kbps,
                sent_kbps: kbps,
                dropped: falling && !viewer.falls_unseen,
            };
            auto.update(now, load, width, height, 60, 0);
            let between = streamed(&auto, &b);
            if shared {
                share_step_up(now, before, between, &mut auto, &mut b);
            }

            let mut h = host(5.0);
            h.dropped = if load.dropped { 3 } else { 0 };
            let mut c = client(viewer.full_decode_ms * pixels(before) / pixels(0));
            if falling && viewer.falls_unseen {
                c.fps = 20.0;
            }
            b.update(now, h, Some(&c), width, height, 0, auto.step());
            let after = streamed(&auto, &b);
            if shared {
                share_step_up(now, between, after, &mut auto, &mut b);
            }
            if after != before {
                steps.push((i, after));
            }
        }
        steps
    }

    /// Steps that go the other way within 60 s of the one before (GOAL-50 C7, as in
    /// `web/test/hardware/diaglog.mjs`).
    fn reversals(steps: &[(u64, usize)]) -> usize {
        let mut from = 0;
        let mut last: Option<(u64, bool)> = None;
        let mut n = 0;
        for &(at, step) in steps {
            let up = step < from;
            if last.is_some_and(|(t, was_up)| was_up != up && at - t <= 60) {
                n += 1;
            }
            last = Some((at, up));
            from = step;
        }
        n
    }

    const FAST: Viewer = Viewer {
        full_decode_ms: 5.0,
        falls_unseen: false,
    };

    #[test]
    fn one_dip_of_the_link_is_followed_down_and_up_once() {
        for shared in [false, true] {
            let dip = |i: u64| if (30..60).contains(&i) { 2 } else { 20 };
            let steps = simulate(shared, (W, H), 300, FAST, dip);
            assert_eq!(steps, vec![(32, 3), (70, 2), (81, 1), (92, 0)], "{shared}");
            assert_eq!(reversals(&steps), 1, "the recovery itself");
        }
    }

    #[test]
    fn a_link_changing_every_15_seconds_stops_moving_the_size() {
        let link = |i: u64| if i / 15 % 2 == 0 { 6 } else { 3 };
        for shared in [false, true] {
            // 1440p: one size serves both rates.
            let steps = simulate(shared, (W, H), 600, FAST, link);
            assert_eq!(steps, vec![(7, 2)], "{shared}");
            // Falls the host doesn't see are taken for a slow decoder: one step up is tried and
            // taken back, and its longer wait never passes between two falls.
            let blamed = Viewer {
                falls_unseen: true,
                ..FAST
            };
            let steps = simulate(shared, (W, H), 600, blamed, link);
            assert_eq!(steps, vec![(7, 2), (17, 3), (43, 2), (49, 3)], "{shared}");
            assert_eq!(reversals(&steps), 2);
            // 1080p: the faster half would carry one size more, tried once.
            let steps = simulate(shared, (1920, 1080), 600, FAST, link);
            assert_eq!(steps, vec![(7, 1), (17, 2), (40, 1), (47, 2)], "{shared}");
            assert_eq!(reversals(&steps), 2);
        }
    }

    #[test]
    fn a_slow_decoder_on_a_link_that_keeps_recovering_stops_flapping() {
        // Too slow for the full size only, so `Bottleneck` lets go in each slow minute and
        // `AutoScale` brings the full size back after it.
        let viewer = Viewer {
            full_decode_ms: 15.0,
            falls_unseen: false,
        };
        let link = |i: u64| if i % 150 < 90 { 20 } else { 2 };
        let old = simulate(false, (W, H), 1500, viewer, link);
        assert_eq!(reversals(&old), 9, "one for every recovery: {old:?}");
        let new = simulate(true, (W, H), 1500, viewer, link);
        assert_eq!(reversals(&new), 2, "{new:?}");
        assert!(
            new.iter().all(|&(at, step)| step > 0 || at < 400),
            "the full size is no longer tried: {new:?}"
        );
    }

    #[test]
    fn a_fast_viewer_gets_the_full_size_back_after_every_dip() {
        // Each dip reads as a slow decoder and comes 40 s after `AutoScale`'s last step up: soon
        // enough for `FLAP_WINDOW`, though the size held until then.
        let viewer = Viewer {
            falls_unseen: true,
            ..FAST
        };
        let link = |i: u64| if i % 100 < 30 { 2 } else { 20 };
        let steps = simulate(true, (W, H), 1500, viewer, link);
        assert_eq!(steps, simulate(false, (W, H), 1500, viewer, link));
        let full: Vec<u64> = steps.iter().filter(|s| s.1 == 0).map(|s| s.0).collect();
        let wanted: Vec<u64> = (0..15).map(|dip| dip * 100 + 62).collect();
        assert_eq!(full, wanted, "{steps:?}");
    }

    #[test]
    fn a_step_up_it_was_told_of_counts_only_for_a_few_seconds() {
        for (quiet, wait) in [(0, Some(RELIEF_AFTER * 2)), (6, None)] {
            let mut r = Run::new();
            r.b.picture_grew(r.t);
            r.seconds(quiet, host(8.0), Some(client(4.0)));
            // Three slow seconds make a step down.
            let o = r.seconds(3, host(8.0), Some(client(15.0)));
            assert_eq!(steps(&o), vec![1]);
            assert_eq!(r.b.relief_after, wait, "after {quiet} quiet seconds");
        }
    }

    #[test]
    fn a_step_up_that_changes_nothing_on_screen_is_not_shared() {
        let now = Instant::now();
        let (mut auto, mut b) = (AutoScale::default(), Bottleneck::default());
        share_step_up(now, 2, 2, &mut auto, &mut b);
        share_step_up(now, 1, 2, &mut auto, &mut b);
        assert_eq!(b.last_growth, None);
        share_step_up(now, 2, 1, &mut auto, &mut b);
        assert_eq!(b.last_growth, Some(now));
    }

    #[test]
    fn a_browser_decoding_nothing_is_not_a_slow_decoder() {
        let mut r = Run::new();
        let mut c = client(0.0);
        c.fps = 0.0;
        c.decode_ms = None;
        let o = r.seconds(30, host(8.0), Some(c));
        assert!(steps(&o).is_empty());
        assert!(o.iter().all(|o| o.report.is_none()));
    }
}
