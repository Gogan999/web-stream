//! A stream over a made-up link by a made-up clock, to see what the bandwidth estimate does.
//!
//! Only the link and the encoder are models. The sender is the real [`Session`] with str0m's pacer,
//! probes and estimator, the browser is another str0m, which sends real feedback. Neither reads the
//! clock itself, so a minute takes as long as the work in it: a quarter of a second in a release
//! build.
//!
//! [`tests`] has some short checks and, to be run by hand, the table the rules of [`crate::recover`]
//! were judged by:
//!
//! ```text
//! cargo test --release -p ws-transport --lib sim::tests::table -- --ignored --nocapture
//! ```
//!
//! `SIM_CASES=slow3,fade` picks cases, `SIM_SEEDS=24` and `SIM_FROM=100` the runs of each,
//! `SIM_SOUNDS=510000` the sound beside the video. `trace` prints one run by the second (`SIM_CASES`,
//! `SIM_FROM`, `SIM_ON=1`, `SIM_SOUND=510000`).
//!
//! # What it can't show
//!
//! It ranks rules; it does not foretell figures.
//!
//! - The shapes are invented: swells, fades, jitter, stalls and outages come from no measurement of a
//!   phone network. The browser reports every 50 ms like clockwork.
//! - Two runs with the same seed differ a little, as str0m makes up its own numbers. The time under
//!   1 Mb/s of 8 runs is good to a few points.
//! - A link that cuts the queue at 400 ms has a 95th percentile of about that whenever it is
//!   overrun, as in all fades. Only the sound tells the rules apart there.
//! - Loss is by chance, packet by packet, not in bursts. Sound sent twice is one packet of twice the
//!   size, so what the second copy saves does not show.
//! - ICE never gives up: an outage ends on the same connection, or with a new one at once.
//! - TCP is no more than a very deep queue. There is one monitor, and no other traffic on the link.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Input, Output, Rtc};
use ws_proto::{AudioDirection, AudioPacket, DisplayId, EncodedFrame, VideoCodec};

use super::{Session, Step, VideoWrite};
use crate::probe::DesiredBitrate;
use crate::recover::{self, Recover};
use crate::{KEPT_ESTIMATE_SHARE, TransportConfig, TransportEvent};

const FRAME: Duration = Duration::from_micros(16_667);
const HOST: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_004);
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_005);
const SOUND: Duration = Duration::from_millis(10);
/// The clock moves in steps of this. It is also the unit of the arrival times in the feedback: str0m
/// drops the rest of each step, which a browser carries over, and with packets that arrive between
/// two units the link would look up to twice as fast as it is.
const TICK: Duration = Duration::from_micros(250);
/// Left out of the figures: the start-up, which is the same with and without restarts.
const LEAD: f64 = 10.0;

/// Small seeded generator (splitmix64), so that a run can be repeated.
#[derive(Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn range(&mut self, from: f64, to: f64) -> f64 {
        from + (to - from) * self.next()
    }
}

pub type OfTime<T> = Box<dyn Fn(f64) -> T>;

pub struct Scenario {
    pub seed: u64,
    pub seconds: f64,
    /// What the link carries, in bits per second, at a time in seconds.
    pub rate: OfTime<f64>,
    /// Seconds between swells of the delay (30 to 70 ms over 250 to 650 ms), if there are any.
    pub swells: Option<f64>,
    pub rtt: Duration,
    /// The way there takes up to this much longer, as chance has it every 50 ms, and the way back with
    /// each packet, both from that second on. Packets stay in order.
    pub jitter: Duration,
    pub back_jitter: Duration,
    pub jitter_from: f64,
    /// From that second the way back takes longer by the last figure, for as long as the second.
    pub back_longer: Option<(f64, f64, Duration)>,
    /// Now and then, every so many seconds, nothing comes back for 0.3 to 0.9 s, and then all of it.
    pub back_stalls: Option<f64>,
    /// Share of the packets lost on the way there, whatever the queue.
    pub loss: f64,
    /// Nothing gets through from that second, for so many.
    pub outage: Option<(f64, f64)>,
    /// The browser connects anew when the outage is over.
    pub reconnects: bool,
    /// The delay gets this much longer at that second, and stays so.
    pub longer: Option<(f64, Duration)>,
    /// The longest queue of the link; what would wait longer is lost.
    pub buffer: Duration,
    /// The picture moves, so the encoder uses all it may; otherwise next to nothing is sent.
    pub moving: OfTime<bool>,
    /// Whether anything is encoded at all.
    pub watched: OfTime<bool>,
    pub sound_bps: u64,
    /// Encoder bitrate setting.
    pub max_video: u64,
    /// The encoder follows its target this much later.
    pub encoder_lag: Duration,
    pub restarts: bool,
    pub trace: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Outcome {
    /// Of the encoder, in Mb/s.
    pub target: f64,
    /// The same over the last 10 s.
    pub end: f64,
    /// Times the target turned after going up or down by more than half as much again.
    pub swings: u32,
    /// Share of the time the target is under 1 Mb/s, and the longest such spell in seconds.
    pub low: f64,
    pub low_spell: f64,
    /// Of the link at a frame's time, in ms.
    pub queue: [f64; 3],
    /// The same, p95 and p99, leaving out 5 s after each change of the link's rate.
    pub settled: [f64; 2],
    /// From a frame's write to the arrival of its last packet, less the link's own delay; ms.
    pub delay: [f64; 2],
    /// Share of the frames dropped for waiting in the pacer.
    pub late: f64,
    /// Share of the sound packets lost, or more than 60 ms late.
    pub sound: f64,
    pub restarts: u32,
    /// The estimate a new connection started from, in Mb/s.
    pub started_anew: f64,
    /// Megabytes over the link in all.
    pub sent: f64,
    /// The encoder's rate in the 2 s before the link's rate first falls, in Mb/s, and how long the
    /// queue is over 50 ms in the 10 s after that, in seconds.
    pub at_fall: (f64, f64),
}

fn percentiles<const N: usize>(mut values: Vec<f64>, at: [f64; N]) -> [f64; N] {
    values.sort_by(f64::total_cmp);
    at.map(|p| {
        values
            .get((values.len() as f64 * p) as usize)
            .copied()
            .unwrap_or_default()
    })
}

/// The delay the swells add at each time: up in a ramp, and down in a fifth of it.
fn swells(every: f64, seconds: f64, rng: &mut Rng) -> impl Fn(f64) -> f64 + use<> {
    let mut all = Vec::new();
    let mut start = 6.0 + rng.range(0.0, every);
    while start < seconds {
        all.push((start, rng.range(0.25, 0.65), rng.range(0.030, 0.070)));
        start += every * rng.range(0.7, 1.3);
    }
    move |t| {
        all.iter()
            .map(|&(start, rise, height)| {
                let up = (t - start) / rise;
                if (0.0..1.0).contains(&up) {
                    height * up
                } else if (1.0..1.2).contains(&up) {
                    height * (1.2 - up) * 5.0
                } else {
                    0.0
                }
            })
            .fold(0.0, f64::max)
    }
}

fn frame_of(index: u64, bytes: usize, at: Instant) -> EncodedFrame {
    let time = ws_proto::mono_micros(at);
    let mut data = vec![0, 0, 0, 1, if index == 0 { 0x65 } else { 0x41 }];
    data.resize(bytes.max(6), 0x55);
    EncodedFrame {
        lane: 0,
        display: DisplayId(0),
        codec: VideoCodec::H264,
        frame_index: index,
        keyframe: index == 0,
        recovers_from: None,
        capture_time: time,
        encode_start_time: time,
        encode_done_time: time,
        width: 1920,
        height: 1080,
        data: data.into(),
    }
}

/// A connection that is about to come up, with the estimate starting at `start`.
fn connect(config: &TransportConfig, start: u64, s: &Scenario, now: Instant) -> (Session, Rtc) {
    let config = TransportConfig {
        initial_bitrate_bps: start,
        ..config.clone()
    };
    let candidate = Candidate::host(HOST, "udp").unwrap();
    let (mut session, offer) = Session::offer(&config, &[candidate], now).unwrap();
    session.desired = DesiredBitrate::with_follow(config.max_bitrate_bps, true);
    session.recover = Recover::with_enabled(start, s.restarts);
    let mut client = Rtc::builder().build(now);
    client.add_local_candidate(Candidate::host(PEER, "udp").unwrap());
    let offer = SdpOffer::from_sdp_string(&offer).unwrap();
    let answer = client.sdp_api().accept_offer(offer).unwrap();
    session.accept_answer(&answer.to_sdp_string()).unwrap();
    (session, client)
}

struct OnWire {
    at: Instant,
    data: Vec<u8>,
}

pub fn run(s: &Scenario) -> Outcome {
    let mut rng = Rng(s.seed.wrapping_mul(7919) + 1);
    let swell = swells(s.swells.unwrap_or(f64::MAX), s.seconds, &mut rng);
    let t0 = Instant::now();
    let config = TransportConfig {
        max_bitrate_bps: s.max_video * 4 / 3 + 500_000,
        ..TransportConfig::default()
    };
    let (mut session, mut client) = connect(&config, config.initial_bitrate_bps, s, t0);
    let mut reconnects = s.reconnects;
    let mut stalls = Vec::new();
    if let Some(every) = s.back_stalls {
        let mut start = 6.0;
        while start < s.seconds {
            start += every * rng.range(0.7, 1.3);
            stalls.push((start, start + rng.range(0.3, 0.9)));
        }
    }

    let one_way = s.rtt / 2;
    let mut down: VecDeque<OnWire> = VecDeque::new();
    let mut up: VecDeque<OnWire> = VecDeque::new();
    let mut free = t0;
    let mut shake = (t0, Duration::ZERO);
    let (mut next_frame, mut next_sound, mut next_sample) = (t0, t0, t0);
    let mut index = 0;
    let mut estimate = config.initial_bitrate_bps;
    let mut now = t0;
    let end = t0 + Duration::from_secs_f64(s.seconds);
    let mut out = Outcome::default();
    let (mut samples, mut low, mut spell, mut target_sum) = (0u32, 0u32, 0u32, 0.0);
    let (mut queues, mut delays) = (Vec::new(), Vec::new());
    let (mut frames, mut late) = (0u32, 0u32);
    let (mut sounds, mut bad_sounds) = (0u32, 0u32);
    let mut last_restart = None;
    let mut targets: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut ends = Vec::new();
    let mut turn: Option<(f64, f64, bool)> = None;
    let mut settled = Vec::new();
    let mut last_rate = ((s.rate)(0.0), 0.0);
    let mut fell: Option<f64> = None;
    let mut recent: VecDeque<f64> = VecDeque::new();

    while now < end {
        let t = (now - t0).as_secs_f64();
        let counted = t >= LEAD;
        let is_shaky = t >= s.jitter_from;
        if is_shaky && !s.jitter.is_zero() && now >= shake.0 {
            shake = (
                now + Duration::from_millis(50),
                s.jitter.mul_f64(rng.next()),
            );
        }
        let is_out = s
            .outage
            .is_some_and(|(from, long)| t >= from && t < from + long);
        if reconnects && s.outage.is_some_and(|(from, long)| t >= from + long) {
            reconnects = false;
            let start = recover::start_estimate(
                estimate,
                session.unconfirmed_best().map(|(bps, _)| bps),
                config.initial_bitrate_bps,
            );
            estimate = ((start as f64 * KEPT_ESTIMATE_SHARE) as u64).min(config.max_bitrate_bps);
            (session, client) = connect(&config, estimate, s, now);
            out.started_anew = estimate as f64 / 1e6;
            index = 0;
            up.clear();
            down.clear();
        }
        while up.front().is_some_and(|p| p.at <= now) {
            let p = up.pop_front().unwrap();
            session.receive(now, Protocol::Udp, PEER, HOST, &p.data);
        }
        while down.front().is_some_and(|p| p.at <= now) {
            let p = down.pop_front().unwrap();
            let contents = p.data.as_slice().try_into().unwrap();
            let packet = Receive {
                proto: Protocol::Udp,
                source: HOST,
                destination: PEER,
                contents,
            };
            client.handle_input(Input::Receive(now, packet)).unwrap();
        }
        client.handle_input(Input::Timeout(now)).unwrap();
        session.timeout(now);

        if targets.back().is_none_or(|(_, e)| *e != estimate) {
            targets.push_back((now, estimate));
        }
        while targets.len() > 1 && targets[1].0 + s.encoder_lag <= now {
            targets.pop_front();
        }
        let video = s.target(targets[0].1);
        let frame_due = now >= next_frame;
        if frame_due {
            next_frame += FRAME;
        }
        if frame_due && (s.watched)(t) && session.is_connected() {
            let bytes = if (s.moving)(t) {
                (video as f64 / 8.0 / 60.0 * rng.range(0.75, 1.25)) as usize
            } else {
                400
            };
            if counted && fell.is_none() {
                recent.push_back(video as f64 / 1e6);
                if recent.len() > 120 {
                    recent.pop_front();
                }
                if (s.rate)(t) < last_rate.0 {
                    fell = Some(t);
                    out.at_fall.0 = recent.iter().sum::<f64>() / recent.len() as f64;
                }
            }
            if fell.is_some_and(|at| t < at + 10.0) && free > now + Duration::from_millis(50) {
                out.at_fall.1 += FRAME.as_secs_f64();
            }
            if last_rate.0 != (s.rate)(t) {
                last_rate = ((s.rate)(t), t);
            }
            if counted {
                let queue = free.saturating_duration_since(now).as_secs_f64() * 1000.0;
                queues.push(queue);
                if t > last_rate.1 + 5.0 {
                    settled.push(queue);
                }
                frames += 1;
            }
            match session.write_video(&frame_of(index, bytes, now), now) {
                VideoWrite::Sent => index += 1,
                VideoWrite::Late => late += u32::from(counted),
                other => panic!("{other:?}"),
            }
        }
        let sound_due = s.sound_bps > 0 && now >= next_sound;
        if sound_due {
            next_sound += SOUND;
        }
        if sound_due && (s.watched)(t) && session.is_connected() {
            let packet = AudioPacket {
                capture_time: ws_proto::mono_micros(now),
                data: vec![0x7f; (s.sound_bps / 800) as usize].into(),
                direction: AudioDirection::Playback,
                sequence: 0,
                sample_rate: 48_000,
                channels: 2,
            };
            session.write_audio(&packet, now);
        }

        let mut stats = None;
        let clock = now;
        let session_next = session.poll_by(
            || clock,
            |step| match step {
                Step::Transmit { data, .. } => {
                    let mut start = free.max(now);
                    if let Some((from, long)) = s.outage.filter(|_| is_out) {
                        start = start.max(t0 + Duration::from_secs_f64(from + long));
                    }
                    if start - now > s.buffer || s.loss > 0.0 && rng.next() < s.loss {
                        return;
                    }
                    let bits = data.len() as f64 * 8.0;
                    out.sent += bits / 8e6;
                    free = start + Duration::from_secs_f64(bits / (s.rate)(t));
                    let mut extra = Duration::from_secs_f64(swell(t)) + shake.1;
                    if let Some((_, by)) = s.longer.filter(|(from, _)| t > *from) {
                        extra += by;
                    }
                    let before = down.back().map_or(now, |p| p.at);
                    down.push_back(OnWire {
                        at: (free + one_way + extra).max(before),
                        data: data.to_vec(),
                    });
                }
                Step::Event(TransportEvent::Stats(st)) => stats = Some(st),
                Step::Event(TransportEvent::TargetBitrate(bps)) => estimate = bps,
                Step::Event(_) => {}
            },
        );
        if let Some(st) = stats {
            let restart = session.recover.last_restarted().map(|r| r.at);
            let new = restart.is_some() && restart != last_restart;
            if new {
                last_restart = restart;
                out.restarts += 1;
            }
            if s.trace {
                println!(
                    "{t:5.1} est {:6.2} target {:6.2} rtt {:4} loss {:.3} queue {:4.0}{}",
                    st.bwe.unwrap_or(0) as f64 / 1e6,
                    s.target(estimate) as f64 / 1e6,
                    st.rtt.map_or(0, |r| r.as_millis()),
                    st.egress_loss.unwrap_or(-1.0),
                    free.saturating_duration_since(now).as_secs_f64() * 1000.0,
                    if new { "  RESTART" } else { "" }
                );
            }
        }
        let client_next = loop {
            match client.poll_output().unwrap() {
                Output::Transmit(_) if is_out => {}
                Output::Transmit(p) => {
                    let mut at = now + one_way;
                    if is_shaky && !s.back_jitter.is_zero() {
                        at += s.back_jitter.mul_f64(rng.next());
                    }
                    if let Some((_, end)) = stalls.iter().find(|(a, b)| t >= *a && t < *b) {
                        at += Duration::from_secs_f64(end - t);
                    }
                    if let Some((from, long, by)) = s.back_longer {
                        if t >= from && t < from + long {
                            at += by;
                        }
                    }
                    up.push_back(OnWire {
                        at: at.max(up.back().map_or(now, |p| p.at)),
                        data: p.contents.to_vec(),
                    });
                }
                Output::Event(str0m::Event::MediaData(m)) if counted => {
                    let sent = m.time.rebase(str0m::media::Frequency::MICROS).numer();
                    let longer = s.longer.filter(|(from, _)| t > *from).map(|(_, by)| by);
                    let own = one_way + longer.unwrap_or_default();
                    let delay = (ws_proto::mono_micros(now) as f64 - sent as f64) / 1000.0
                        - own.as_secs_f64() * 1000.0;
                    if m.params.spec().codec.is_video() {
                        delays.push(delay);
                    } else {
                        sounds += 1;
                        bad_sounds += u32::from(delay > 60.0);
                    }
                }
                Output::Event(_) => {}
                Output::Timeout(at) => break at,
            }
        };
        if now >= next_sample {
            next_sample += Duration::from_millis(100);
            if counted {
                let video = s.target(estimate);
                samples += 1;
                target_sum += video as f64 / 1e6;
                if t >= s.seconds - 10.0 {
                    ends.push(video as f64 / 1e6);
                }
                let v = video as f64;
                turn = Some(match turn {
                    None => (v, v, true),
                    // Lowest and highest since the last turn, and whether it was going up.
                    Some((lowest, highest, rising)) => {
                        let (lowest, highest) = (lowest.min(v), highest.max(v));
                        if rising && v * 1.5 < highest {
                            out.swings += 1;
                            (v, v, false)
                        } else if !rising && v > lowest * 1.5 {
                            out.swings += 1;
                            (v, v, true)
                        } else {
                            (lowest, highest, rising)
                        }
                    }
                });
                spell = if video < 1_000_000 { spell + 1 } else { 0 };
                low += u32::from(video < 1_000_000);
                out.low_spell = out.low_spell.max(f64::from(spell) / 10.0);
            }
        }
        let next = [
            Some(session_next),
            Some(client_next),
            Some(next_frame),
            (s.sound_bps > 0).then_some(next_sound),
            down.front().map(|p| p.at),
            up.front().map(|p| p.at),
        ];
        let next = next.into_iter().flatten().min().unwrap();
        let ticks = (next.max(now + TICK) - t0)
            .as_micros()
            .div_ceil(TICK.as_micros());
        now = t0 + TICK * ticks as u32;
    }
    session.log_end();
    out.target = target_sum / f64::from(samples);
    out.end = ends.iter().sum::<f64>() / ends.len() as f64;
    out.low = f64::from(low) / f64::from(samples);
    out.queue = percentiles(queues, [0.5, 0.95, 0.99]);
    out.settled = percentiles(settled, [0.95, 0.99]);
    out.delay = percentiles(delays, [0.5, 0.95]);
    out.late = f64::from(late) / f64::from(frames);
    let due = (s.seconds - LEAD) * 100.0;
    out.sound = if s.sound_bps > 0 {
        (due - f64::from(sounds) + f64::from(bad_sounds)).max(0.0) / due
    } else {
        0.0
    };
    out
}

impl Scenario {
    /// What the host encodes at for an estimate: most of it, and room for the sound.
    fn target(&self, estimate: u64) -> u64 {
        let video = estimate * 3 / 4;
        if self.sound_bps == 0 {
            return video.clamp(500_000, self.max_video);
        }
        let beside_sound = (estimate * 95 / 100).saturating_sub(self.sound_bps);
        video.min(beside_sound).clamp(300_000, self.max_video)
    }
}

mod tests {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::{EnvFilter, Layer};

    use super::*;

    /// Of the cases the rule was made with, then of the ones it was only checked on.
    const MADE_WITH: [&str; 4] = ["swell", "fade", "slow3", "slow1.5"];
    const CHECKED: [&str; 56] = [
        "slow3 shaky",
        "slow5 shaky",
        "dip shaky",
        "tight 3 back",
        "tight 3 longer",
        "steady stalls",
        "slow3 stalls",
        "tight 24 back",
        "tight 30 back",
        "tight 40 back",
        "steady back",
        "steady back lag",
        "steady jitter",
        "swell jitter",
        "steady far setting 80",
        "steady far setting 100",
        "steady setting 150",
        "steady far setting 80 falls",
        "slow1 queue 1000",
        "slow0.8 queue 1000",
        "slow0.8 queue 2000",
        "outage 2",
        "outage 5",
        "outage 5 again",
        "outage 5 queue 5000",
        "swell lossy 1",
        "swell lossy 3",
        "slow3 lossy 1",
        "slow2 twice",
        "slow3 lag",
        "slow3 queue 5000",
        "parked",
        "longer",
        "longer moving",
        "slow3 queue 1000",
        "slow8 queue 1000",
        "fade queue 1000",
        "radio 25",
        "radio 8",
        "slow2",
        "slow5",
        "slow8",
        "slow12",
        "slow3 steady",
        "two steps",
        "back after 20 s",
        "fade every 7 s",
        "slow3 queue 50",
        "slow3 queue 300",
        "fade queue 50",
        "swell rtt 30",
        "swell rtt 120",
        "slow3 rtt 30",
        "slow3 rtt 120",
        "slow3 quiet",
        "slow3 moving",
    ];

    fn slow(from: f64, bps: f64) -> OfTime<f64> {
        Box::new(move |t| if t > from { bps } else { 20e6 })
    }

    fn fades(every: f64, phase: f64) -> OfTime<f64> {
        Box::new(move |t| {
            if (t + phase) % every > every - 1.5 {
                0.8e6
            } else {
                20e6
            }
        })
    }

    fn case(name: &str, seed: u64) -> Scenario {
        let mut rng = Rng(seed.wrapping_mul(104_729));
        // Where the shaking and the link's cycles start, and when it gets slow.
        let (motion, cycle, from) = (
            rng.range(0.0, 8.0),
            rng.range(0.0, 5.0),
            rng.range(15.0, 20.0),
        );
        let mut s = Scenario {
            seed,
            seconds: 75.0,
            rate: Box::new(|_| 40e6),
            swells: None,
            rtt: Duration::from_millis(60),
            jitter: Duration::ZERO,
            back_jitter: Duration::ZERO,
            jitter_from: 0.0,
            back_longer: None,
            back_stalls: None,
            loss: 0.0,
            outage: None,
            reconnects: false,
            longer: None,
            buffer: Duration::from_millis(400),
            moving: Box::new(move |t| (t + motion) % 8.0 < 6.0),
            watched: Box::new(|_| true),
            sound_bps: 0,
            max_video: 20_000_000,
            encoder_lag: Duration::ZERO,
            restarts: false,
            trace: false,
        };
        let mut words = name.split(' ');
        let falls = name.contains("falls");
        let base = words.next().unwrap();
        if let Some(mbps) = base.strip_prefix("slow") {
            s.rate = slow(from, mbps.parse::<f64>().unwrap() * 1e6);
            s.swells = Some(12.0);
        }
        match base {
            "swell" => s.swells = Some(12.0),
            "fade" => s.rate = fades(15.0, cycle),
            "two" => {
                s.rate = Box::new(move |t| match t {
                    t if t < from => 20e6,
                    t if t < from + 15.0 => 6e6,
                    _ => 2e6,
                });
                s.swells = Some(12.0);
                return s;
            }
            // A rate that changes all the time around that many Mb/s, and a swell every few seconds.
            "radio" => {
                let around: f64 = words.next().unwrap().parse().unwrap();
                let rates: Vec<f64> = (0..200)
                    .map(|_| around * 1e6 * 2f64.powf(rng.range(-1.0, 1.0)))
                    .collect();
                s.rate = Box::new(move |t| rates[(t / 0.7) as usize]);
                s.swells = Some(4.0);
                return s;
            }
            // The phone changes cells: a longer way, but the link is as fast.
            "longer" => {
                s.rate = Box::new(|_| 15e6);
                s.longer = Some((from, Duration::from_millis(90)));
                s.swells = Some(12.0);
            }
            // A link faster than most of the stream needs, that far away.
            "steady" => {}
            // A fast one that is slow for 3 s, with any jitter only after that.
            "dip" => {
                s.rate = Box::new(move |t| {
                    if t > from && t < from + 3.0 {
                        3e6
                    } else {
                        40e6
                    }
                });
                s.jitter_from = from + 3.0;
            }
            // One that the stream fills nearly, or quite.
            "tight" => {
                let mbps: f64 = words.next().unwrap().parse().unwrap();
                s.rate = Box::new(move |_| mbps * 1e6);
                s.moving = Box::new(|_| true);
            }
            "outage" => {
                s.rate = Box::new(|_| 20e6);
                let long = words.next().unwrap().parse().unwrap();
                s.outage = Some((from, long));
            }
            // Nobody watches: no picture at all.
            "parked" => {
                s.swells = Some(12.0);
                s.watched = Box::new(|t| t < 15.0);
            }
            "back" => {
                s.rate = Box::new(move |t| {
                    if t > from && t < from + 20.0 {
                        2e6
                    } else {
                        20e6
                    }
                });
                return s;
            }
            _ => {}
        }
        while let Some(word) = words.next() {
            match word {
                "steady" => s.swells = None,
                "far" => s.rtt = Duration::from_millis(120),
                "swells" => s.swells = Some(12.0),
                "setting" => {
                    let mbps: f64 = words.next().unwrap().parse().unwrap();
                    s.max_video = (mbps * 1e6) as u64;
                    s.rate = Box::new(move |t| {
                        if falls && t > from {
                            6e6
                        } else {
                            1.6 * mbps * 1e6
                        }
                    });
                }
                "longer" => s.longer = Some((from, Duration::from_millis(90))),
                "back" => s.back_longer = Some((from, 2.2, Duration::from_millis(100))),
                "jitter" => s.back_jitter = Duration::from_millis(60),
                "shaky" => {
                    s.jitter = Duration::from_millis(60);
                    s.back_jitter = s.jitter;
                }
                "stalls" => s.back_stalls = Some(5.0),
                "lossy" => s.loss = words.next().unwrap().parse::<f64>().unwrap() / 100.0,
                "again" => s.reconnects = true,
                "lag" => s.encoder_lag = Duration::from_millis(500),
                "twice" => s.sound_bps = 860_000,
                "quiet" => s.moving = Box::new(|_| false),
                "moving" => s.moving = Box::new(|_| true),
                "every" => {
                    s.rate = fades(words.next().unwrap().parse().unwrap(), cycle);
                    words.next();
                }
                "falls" => {}
                "queue" => s.buffer = Duration::from_millis(words.next().unwrap().parse().unwrap()),
                "rtt" => s.rtt = Duration::from_millis(words.next().unwrap().parse().unwrap()),
                _ => panic!("{word}"),
            }
        }
        s
    }

    fn mean(outcomes: &[Outcome], of: impl Fn(&Outcome) -> f64) -> f64 {
        outcomes.iter().map(of).sum::<f64>() / outcomes.len() as f64
    }

    /// The case with each seed, eight at a time, so that the PC stays usable.
    fn runs(
        name: &str,
        seeds: std::ops::Range<u64>,
        sound_bps: u64,
        restarts: bool,
    ) -> Vec<Outcome> {
        let next = AtomicU64::new(seeds.start);
        let work = || {
            let mut done = Vec::new();
            loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= seeds.end {
                    return done;
                }
                let mut s = case(name, seed);
                s.sound_bps = if sound_bps > 0 {
                    s.sound_bps.max(sound_bps)
                } else {
                    0
                };
                s.restarts = restarts;
                done.push((seed, run(&s)));
            }
        };
        let mut all: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8).map(|_| scope.spawn(work)).collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        all.sort_by_key(|(seed, _)| *seed);
        all.into_iter().map(|(_, o)| o).collect()
    }

    #[test]
    #[ignore = "a table to look at"]
    fn table() {
        let get = |n: &str, or: u64| std::env::var(n).map_or(or, |v| v.parse().unwrap());
        let seeds = get("SIM_FROM", 1)..get("SIM_FROM", 1) + get("SIM_SEEDS", 12);
        let only = std::env::var("SIM_CASES").unwrap_or_default();
        let sounds = std::env::var("SIM_SOUNDS").unwrap_or("0,510000".into());
        println!(
            "case|snd|arm|target|end|swings|low%|spell|q50|q95|q99|s95|s99|d50|d95|late%|bad%|n|MB"
        );
        for name in MADE_WITH.iter().chain(&CHECKED) {
            if !only.is_empty() && !only.split(',').any(|o| o == *name) {
                continue;
            }
            for sound in sounds.split(',') {
                let sound: u64 = sound.parse().unwrap();
                if sound == 0 && name.contains("twice") {
                    continue;
                }
                for on in [false, true] {
                    let arm = if on { "on" } else { "off" };
                    let o = runs(name, seeds.clone(), sound, on);
                    println!(
                        "{name}|{}|{arm}|{:.2}|{:.2}|{:.1}|{:.1}|{:.1}|{:.0}|{:.0}|{:.0}|{:.0}|{:.0}|{:.0}|{:.0}|{:.1}|{:.1}|{:.1}|{:.0}",
                        sound / 1000,
                        mean(&o, |o| o.target),
                        mean(&o, |o| o.end),
                        mean(&o, |o| f64::from(o.swings)),
                        mean(&o, |o| o.low * 100.0),
                        mean(&o, |o| o.low_spell),
                        mean(&o, |o| o.queue[0]),
                        mean(&o, |o| o.queue[1]),
                        mean(&o, |o| o.queue[2]),
                        mean(&o, |o| o.settled[0]),
                        mean(&o, |o| o.settled[1]),
                        mean(&o, |o| o.delay[0]),
                        mean(&o, |o| o.delay[1]),
                        mean(&o, |o| o.late * 100.0),
                        mean(&o, |o| o.sound * 100.0),
                        mean(&o, |o| f64::from(o.restarts)),
                        mean(&o, |o| o.sent),
                    );
                }
            }
        }
    }

    /// GOAL-50 G-D37: without restarts a swell of the delay costs a moving stream a good part of the
    /// time, on a link that carries 40 Mb/s.
    #[test]
    fn swells_do_not_keep_the_stream_down() {
        let off = runs("swell", 1..5, 0, false);
        let on = runs("swell", 1..5, 0, true);
        assert!(mean(&off, |o| o.low) > 0.08, "nothing collapsed: {off:?}");
        assert!(on.iter().all(|o| o.restarts > 0));
        assert!(
            mean(&on, |o| o.low) < mean(&off, |o| o.low) / 2.0,
            "{on:?} {off:?}"
        );
    }

    /// The other side of it: a link that really got slow hardly gets a longer queue. Over 24 seeds its
    /// 95th percentile is 166 ms against 150, as a stream that is up has more under way when the link falls.
    #[test]
    fn a_slow_link_gets_hardly_a_longer_queue() {
        let off = runs("slow1.5", 1..5, 510_000, false);
        let on = runs("slow1.5", 1..5, 510_000, true);
        assert!(
            mean(&on, |o| o.queue[1]) < mean(&off, |o| o.queue[1]) + 30.0,
            "{on:?} {off:?}"
        );
    }

    /// The way back takes 100 ms longer for two reports, on a link that is otherwise steady. Nothing may
    /// be left of that: there is no swell that would move the estimate and set the host free.
    #[test]
    fn a_moment_of_a_long_round_trip_leaves_nothing_behind() {
        let off = runs("tight 24 back", 1..4, 510_000, false);
        let on = runs("tight 24 back", 1..4, 510_000, true);
        assert!(
            mean(&on, |o| o.end) > mean(&off, |o| o.end) * 0.85,
            "{on:?} {off:?}"
        );
    }

    /// At 80 Mb/s the 1000 packets str0m remembers are gone before their feedback is back over 120 ms.
    #[test]
    fn a_long_fast_link_is_not_slowed_down() {
        let o = run(&Scenario {
            restarts: true,
            seconds: 25.0,
            ..case("steady far setting 80", 1)
        });
        assert!(o.end > 60.0 && o.swings == 0, "{o:?}");
    }

    /// A new connection starts from the estimate of before the outage that ended the last one.
    #[test]
    fn an_outage_does_not_use_up_the_estimate() {
        let o = run(&Scenario {
            restarts: true,
            seconds: 27.0,
            moving: Box::new(|_| true),
            ..case("outage 5 again", 1)
        });
        assert!(o.started_anew > 10.0, "{o:?}");
    }

    /// How long the queue stands after the link falls, by how fast the stream was before.
    #[test]
    #[ignore = "a table to look at"]
    fn falls() {
        for name in ["slow1.5", "slow3", "slow8", "back after 20 s"] {
            for sound in [0, 510_000] {
                let arms = [false, true].map(|on| {
                    let mut all = runs(name, 1..25, sound, on);
                    all.extend(runs(name, 25..49, sound, on));
                    all
                });
                let mut line = format!("{name:16} {:3}", sound / 1000);
                for (what, fast) in [("both fast", true), ("off slow", false)] {
                    let pairs: Vec<_> = arms[0]
                        .iter()
                        .zip(&arms[1])
                        .filter(|(off, on)| on.at_fall.0 > 8.0 && (off.at_fall.0 > 8.0) == fast)
                        .collect();
                    let n = pairs.len() as f64;
                    let off = pairs.iter().map(|p| p.0.at_fall.1).sum::<f64>() / n;
                    let on = pairs.iter().map(|p| p.1.at_fall.1).sum::<f64>() / n;
                    line += &format!(" | {what} n {n:2} off {off:.2} s on {on:.2} s");
                }
                println!("{line}");
            }
        }
    }

    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A run under the log the host's programs have (`ws_host::logging`), and what is in it.
    fn logged(s: &Scenario) -> (Outcome, Vec<String>) {
        let written = Written::default();
        let to = written.clone();
        let lines = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(move || to.clone())
            .with_filter(EnvFilter::new("info,str0m=warn"));
        let subscriber = tracing_subscriber::registry()
            .with(lines)
            .with(crate::probe_listener());
        let out = tracing::subscriber::with_default(subscriber, || run(s));
        let written = written.0.lock().unwrap().clone();
        let lines = String::from_utf8(written).unwrap();
        (out, lines.lines().map(|l| l.trim().to_string()).collect())
    }

    /// The figure called `name` in a line of the log.
    fn figure<'a>(line: &'a str, name: &str) -> &'a str {
        let found = line.split(' ').find_map(|f| {
            let (n, v) = f.split_once('=')?;
            (n == name).then_some(v)
        });
        found.unwrap_or_else(|| panic!("no {name} in {line}"))
    }

    fn number(line: &str, name: &str) -> u32 {
        figure(line, name).parse().unwrap()
    }

    /// The ordinary log of a phone link that shakes, and of one that does not: only this crate's own
    /// lines, each with figures that fit together.
    #[test]
    fn the_log_says_that_a_shaky_link_bunches_the_probes() {
        for (name, shaky) in [("steady shaky", true), ("steady", false)] {
            let mut bunched = 0;
            for seed in 1..4 {
                let (_, lines) = logged(&Scenario {
                    restarts: true,
                    ..case(name, seed)
                });
                let ours = "INFO ws_transport::session: bandwidth ";
                assert!(lines.iter().all(|l| l.starts_with(ours)), "{lines:#?}");
                let of = |what: &str| {
                    let found = lines.iter().filter(|l| l.contains(what));
                    found.collect::<Vec<_>>()
                };
                assert_eq!(of("after connecting: ").len(), 1, "{lines:#?}");
                assert_eq!(of("last minute: ").len(), 1, "{lines:#?}");
                let whole = of("whole connection: ");
                assert_eq!(whole.len(), 1, "{lines:#?}");
                let whole = whole[0];
                bunched += number(whole, "bunched");
                let over = number(whole, "bunched") + number(whole, "rejected_otherwise");
                let over = over + number(whole, "measured");
                let probes = number(whole, "probes");
                assert!(over > 0 && over <= probes && over + 8 > probes, "{whole}");
                for line in of("estimator restarted") {
                    assert_ne!(figure(line, "probes"), "0", "{line}");
                }
            }
            assert_eq!(bunched > 0, shaky, "{name}: {bunched}");
        }
    }

    /// The restarts of 25 December that stood at the 300 kb/s they began from: what the link did to
    /// the probes was all the estimator got, as hardly anything else was sent.
    #[test]
    fn a_restart_whose_probes_are_all_thrown_away_is_unanswered() {
        let mut unanswered = 0;
        for seed in 1..17 {
            let (_, lines) = logged(&Scenario {
                restarts: true,
                watched: Box::new(|t| t < 12.0 || t % 2.0 < 0.3),
                ..case("steady shaky", seed)
            });
            for line in lines.iter().filter(|l| l.contains("estimator restarted")) {
                let stands = figure(line, "now_kbps") == figure(line, "start_kbps");
                let result = figure(line, "result");
                assert_eq!(result == "\"unanswered\"", stands, "{line}");
                if stands {
                    unanswered += 1;
                    assert_eq!(figure(line, "measured"), "0", "{line}");
                    assert_eq!(figure(line, "highest_kbps"), "none", "{line}");
                    let first = figure(line, "first_rejection");
                    assert!(first.starts_with("bunched:"), "{line}");
                }
            }
        }
        assert!(unanswered > 0);
    }

    /// The log must not change what it is about. str0m draws numbers of its own, so two runs with the
    /// same seed differ a little anyway.
    #[test]
    fn the_rates_are_the_same_whether_or_not_the_probes_are_logged() {
        let scenario = |seed| Scenario {
            restarts: true,
            ..case("swell", seed)
        };
        let without: Vec<_> = (1..9).map(|seed| run(&scenario(seed))).collect();
        let with: Vec<_> = (1..9).map(|seed| logged(&scenario(seed)).0).collect();
        let target = |all: &[Outcome]| mean(all, |o| o.target);
        let ratio = target(&with) / target(&without);
        println!(
            "target {:.3} and {:.3} Mb/s",
            target(&without),
            target(&with)
        );
        assert!((0.9..1.1).contains(&ratio), "{ratio}");
    }

    /// What the listener takes: the time for a minute of a stream without it and with it, and the
    /// lines it is given.
    #[test]
    #[ignore = "a figure to look at"]
    fn cost() {
        for name in ["swell", "steady shaky", "steady far setting 80"] {
            let scenario = |seed| Scenario {
                restarts: true,
                ..case(name, seed)
            };
            let (mut without, mut with, mut megabytes) = (0.0, 0.0, 0.0);
            let lines = Arc::new(AtomicU64::new(0));
            for seed in 1..25 {
                let quiet = tracing_subscriber::registry().with(
                    tracing_subscriber::fmt::layer()
                        .with_writer(std::io::sink)
                        .with_filter(EnvFilter::new("info,str0m=warn")),
                );
                let start = Instant::now();
                tracing::subscriber::with_default(quiet, || run(&scenario(seed)));
                without += start.elapsed().as_secs_f64();
                let start = Instant::now();
                megabytes += logged(&scenario(seed)).0.sent;
                with += start.elapsed().as_secs_f64();
                let counter = lines.clone();
                let count = tracing_subscriber::fmt::layer()
                    .with_writer(move || {
                        counter.fetch_add(1, Ordering::Relaxed);
                        std::io::sink()
                    })
                    .with_filter(EnvFilter::new(
                        "off,str0m::pacer::leaky=trace,str0m::bwe_::probe::estimator=trace,\
                         str0m::bwe_::delay::trendline=trace",
                    ));
                let count = tracing_subscriber::registry().with(count);
                tracing::subscriber::with_default(count, || run(&scenario(seed)));
            }
            let seconds = 24.0 * scenario(1).seconds;
            println!(
                "{name}: {:.3} -> {:.3} ms of work a second of stream, {:.0} lines a second, {:.1} Mb/s",
                without * 1000.0 / seconds,
                with * 1000.0 / seconds,
                lines.load(Ordering::Relaxed) as f64 / seconds,
                megabytes * 8.0 / seconds,
            );
        }
    }

    #[test]
    #[ignore = "a log to look at"]
    fn log() {
        let get = |n: &str| std::env::var(n).ok();
        let from = get("SIM_FROM").map_or(1, |v| v.parse().unwrap());
        let seeds = get("SIM_SEEDS").map_or(1, |v| v.parse().unwrap());
        for name in get("SIM_CASES").unwrap_or("steady shaky".into()).split(',') {
            for seed in from..from + seeds {
                let mut s = case(name, seed);
                s.restarts = true;
                for line in logged(&s).1 {
                    println!("{name} {seed}: {line}");
                }
            }
        }
    }

    #[test]
    #[ignore = "a trace to look at"]
    fn trace() {
        let get = |n: &str| std::env::var(n).ok();
        let seed = get("SIM_FROM").map_or(1, |v| v.parse().unwrap());
        let mut s = case(&get("SIM_CASES").unwrap_or("slow3".into()), seed);
        s.trace = true;
        s.restarts = get("SIM_ON").is_some();
        s.sound_bps = get("SIM_SOUND").map_or(s.sound_bps, |v| v.parse().unwrap());
        println!("{:?}", run(&s));
    }
}
