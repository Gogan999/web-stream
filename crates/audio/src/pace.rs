//! Keeps the encoder's clock on real time while nothing plays.
//!
//! Packet timestamps count samples, so a receiver hears no steps. The price is that whatever the
//! samples and the real time differ by stays in every later timestamp. Windows delivers nothing
//! while the output is idle, and sound returns at any moment and sometimes several buffers at once,
//! so the two part a little at each pause. This takes the difference back where it cannot be
//! heard: by the amount of silence sent. Sound is never cut, and nothing is put inside it.

use std::time::{Duration, Instant};

use ws_proto::AudioPacket;

use crate::Result;
use crate::convert::CHANNELS;
use crate::encode::{FRAME_DURATION, FRAME_SAMPLES, OpusFrameEncoder, micros_mono};

const FRAME_MICROS: i64 = FRAME_DURATION.as_micros() as i64;
/// How far behind real time silence is sent: room for the 10 ms sound returns with. What is still
/// missing then goes in front of the sound and delays it, so more room costs delay. The 30 ms at
/// once from a device's first start do not fit, and leave the clock about 20 ms ahead until the
/// next silence.
const SILENCE_BEHIND: Duration = Duration::from_millis(10);
/// Sound that stops arriving for less than this is late, not over.
const SOUND_LATE: Duration = Duration::from_millis(60);
/// At most 100 ms of silence at once. After a longer standstill the encoder's clock jumps, which
/// nobody hears: nothing was sent meanwhile.
const MAX_SILENCE_FRAMES: i64 = 10;
/// Silent buffers that always go out after sound, so a decoder ends on silence, not on sound it
/// would have to extend, when packets then pause.
const SILENCE_AFTER_SOUND: u32 = 3;

pub(crate) struct Pace {
    /// Where the clock starts if nothing was encoded yet.
    started: Instant,
    /// Silent buffers encoded since the last sound.
    quiet: u32,
    /// The last silence was made here, because the device had nothing.
    filled: bool,
    last_data: Instant,
    zeros: Vec<f32>,
    /// What the next silence starts with: the end of the sound, if a resampler still held it.
    tail: Vec<f32>,
}

impl Pace {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            quiet: SILENCE_AFTER_SOUND,
            filled: true,
            last_data: now,
            zeros: vec![0.0; MAX_SILENCE_FRAMES as usize * FRAME_SAMPLES * CHANNELS],
            tail: vec![],
        }
    }

    /// Encodes captured samples, the first of them captured at `captured_at`.
    pub(crate) fn push(
        &mut self,
        encoder: &mut OpusFrameEncoder,
        samples: &[f32],
        captured_at: Instant,
        now: Instant,
        emit: &mut impl FnMut(AudioPacket),
    ) -> Result<()> {
        self.last_data = now;
        let silent = samples.iter().all(|s| *s == 0.0);
        if silent || self.quiet > 0 {
            let behind = self.behind(encoder, captured_at);
            let length = (samples.len() / CHANNELS) as i64 * FRAME_MICROS / FRAME_SAMPLES as i64;
            if silent && self.quiet >= SILENCE_AFTER_SOUND && -behind >= length {
                return Ok(());
            }
            // Whole frames: with a part of one, every later packet would wait for the rest. While
            // the device runs, less than one is only packets being read early or late.
            let round = if self.filled { FRAME_MICROS / 2 } else { 0 };
            self.silence(encoder, (behind + round) / FRAME_MICROS, captured_at, emit)?;
        }
        self.quiet = if silent {
            self.quiet.saturating_add(1)
        } else {
            0
        };
        self.filled = false;
        encoder.push(samples, captured_at, emit)
    }

    /// Sends the silence that is due when the device has nothing. It is made here and does not go
    /// through the resampler, so when it starts, `flush` is to give out what that still holds.
    pub(crate) fn idle(
        &mut self,
        encoder: &mut OpusFrameEncoder,
        now: Instant,
        flush: impl FnOnce(&mut Vec<f32>),
        emit: &mut impl FnMut(AudioPacket),
    ) -> Result<()> {
        if self.quiet == 0 && now.duration_since(self.last_data) < SOUND_LATE {
            return Ok(());
        }
        let until = now.checked_sub(SILENCE_BEHIND).unwrap_or(now);
        let frames = self.behind(encoder, until) / FRAME_MICROS;
        if frames > 0 && !self.filled {
            self.filled = true;
            flush(&mut self.tail);
        }
        self.silence(encoder, frames, until, emit)
    }

    /// Sends up to `frames` frames of silence that end at `until`.
    fn silence(
        &mut self,
        encoder: &mut OpusFrameEncoder,
        frames: i64,
        until: Instant,
        emit: &mut impl FnMut(AudioPacket),
    ) -> Result<()> {
        let frames = frames.min(MAX_SILENCE_FRAMES);
        if frames <= 0 {
            return Ok(());
        }
        self.quiet = self.quiet.saturating_add(frames as u32);
        let from = until
            .checked_sub(FRAME_DURATION * frames as u32)
            .unwrap_or(until);
        let length = frames as usize * FRAME_SAMPLES * CHANNELS;
        let samples = if self.tail.is_empty() {
            &self.zeros[..length]
        } else {
            // In place of the first silence, not before it: a part of a frame more, and every later
            // packet would wait for the rest.
            self.tail.resize(length, 0.0);
            &self.tail[..]
        };
        let drift = encoder.drift();
        encoder.push(samples, from, emit)?;
        encoder.set_drift(drift);
        self.tail.clear();
        Ok(())
    }

    /// Microseconds from the end of what `encoder` was given to `at`, without what a card slower than
    /// the PC's clock made of it.
    fn behind(&self, encoder: &OpusFrameEncoder, at: Instant) -> i64 {
        let end = encoder
            .clock_end()
            .unwrap_or_else(|| micros_mono(self.started));
        micros_mono(at) as i64 - end as i64 - encoder.drift() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::{Converter, InputFormat, SampleFormat};
    use bytes::Bytes;

    const PACKET: Duration = FRAME_DURATION;
    /// The capture loop's wait.
    const POLL: Duration = Duration::from_millis(5);

    struct Sent {
        at: Duration,
        stamp: i64,
        data: Bytes,
    }

    impl Sent {
        fn micros(&self) -> i64 {
            opus::packet::get_nb_samples(&self.data, 48_000).unwrap() as i64 * 1_000 / 48
        }
    }

    fn keep(sent: &mut Vec<Sent>, at: Duration) -> impl FnMut(AudioPacket) {
        move |p| {
            sent.push(Sent {
                at,
                stamp: p.capture_time as i64,
                data: p.data,
            })
        }
    }

    /// A sound card and the capture loop on simulated time.
    struct Rig {
        start: Instant,
        now: Duration,
        encoder: OpusFrameEncoder,
        pace: Pace,
        sent: Vec<Sent>,
        /// Frames of sound given to the capture.
        sound: usize,
        /// After each packet of sound: the clock's end minus the real time of the packet's end.
        lead: Vec<(Duration, i64)>,
        /// What a resampler would still hold when silence starts, and how often it was asked for.
        tail: Vec<f32>,
        flushes: usize,
        /// What the card's buffers go through; holds nothing back at 48 kHz.
        converter: Converter,
    }

    impl Rig {
        fn new() -> Self {
            Self::with_card(48_000)
        }

        /// A card that runs at `rate`, for [`Self::read_card`].
        fn with_card(rate: u32) -> Self {
            // Timestamps count from the first use of the clock.
            let _ = micros_mono(Instant::now());
            let start = Instant::now();
            let mut encoder = OpusFrameEncoder::new(64_000).unwrap();
            // Only the timestamps matter here.
            encoder.codec_mut().set_complexity(0).unwrap();
            Self {
                start,
                now: Duration::ZERO,
                encoder,
                pace: Pace::new(start),
                sent: vec![],
                sound: 0,
                lead: vec![],
                tail: vec![],
                flushes: 0,
                converter: Converter::new(InputFormat {
                    format: SampleFormat::F32,
                    channels: CHANNELS,
                    rate,
                }),
            }
        }

        fn wait(&mut self, d: Duration) {
            self.wait_polling(d, POLL);
        }

        fn wait_polling(&mut self, d: Duration, poll: Duration) {
            let end = self.now + d;
            while self.now + poll <= end {
                self.now += poll;
                let mut emit = keep(&mut self.sent, self.now);
                let flush = |out: &mut Vec<f32>| {
                    self.flushes += 1;
                    out.extend_from_slice(&self.tail);
                    self.converter.flush(out);
                };
                self.pace
                    .idle(&mut self.encoder, self.start + self.now, flush, &mut emit)
                    .unwrap();
            }
            self.now = end;
        }

        /// The loop finds `packets` 10 ms packets at once; the last was captured up to now.
        fn read(&mut self, packets: u32, level: f32) {
            let samples = tone(level);
            for left in (1..=packets).rev() {
                self.give(&samples, PACKET * left);
                if level != 0.0 {
                    self.sound += 1;
                    let at = self.start + self.now;
                    let real = micros_mono(at - PACKET * (left - 1)) as i64;
                    let end = self.encoder.clock_end().unwrap() as i64;
                    self.lead.push((self.now, end - real));
                }
            }
        }

        fn give(&mut self, samples: &[f32], age: Duration) {
            let now = self.start + self.now;
            let mut emit = keep(&mut self.sent, self.now);
            self.pace
                .push(&mut self.encoder, samples, now - age, now, &mut emit)
                .unwrap();
        }

        /// `d` of packets, one every `period`.
        fn run(&mut self, d: Duration, period: Duration, level: f32) {
            let end = self.now + d;
            while self.now + period <= end {
                self.now += period;
                self.read(1, level);
            }
        }

        /// How long the card takes for `frames` of its own.
        fn period(&self, frames: usize) -> Duration {
            Duration::from_secs_f64(frames as f64 / f64::from(self.converter.input().rate))
        }

        /// The loop finds `buffers` of `frames` at once and converts them; the last was captured up
        /// to now.
        fn read_card(&mut self, frames: usize, buffers: u32, level: f32) {
            let period = self.period(frames);
            let delay = self.converter.delay();
            let bytes: Vec<u8> = (0..frames * CHANNELS)
                .map(|i| ((i / CHANNELS) as f32 / 48.0 * std::f32::consts::TAU).sin() * level)
                .flat_map(f32::to_le_bytes)
                .collect();
            let mut samples = vec![];
            for left in (1..=buffers).rev() {
                samples.clear();
                self.converter.push(&bytes, &mut samples);
                self.give(&samples, period * left + delay);
                let pending = self.encoder.pending_samples();
                assert!(pending < FRAME_SAMPLES, "{pending} samples wait");
                if level != 0.0 {
                    let at = self.start + self.now;
                    let real = micros_mono(at - period * (left - 1) - delay) as i64;
                    let end = self.encoder.clock_end().unwrap() as i64;
                    self.lead.push((self.now, end - real));
                }
            }
        }

        /// Buffers of `frames` from the card, one at a time, until `end`.
        fn run_card(&mut self, end: Duration, frames: usize, level: f32) {
            let period = self.period(frames);
            while self.now + period <= end {
                self.now += period;
                self.read_card(frames, 1, level);
            }
        }

        /// Where the stamps do not follow on from each other, but for what DTX left out.
        fn steps(&self) -> Vec<(Duration, i64)> {
            self.sent
                .windows(2)
                .filter(|w| Self::left_out(w) == 0)
                .map(|w| (w[1].at, w[1].stamp - w[0].stamp, w[0].micros()))
                .filter(|(_, step, length)| step != length)
                .map(|(at, step, _)| (at, step))
                .collect()
        }

        /// Frames of silence the encoder left out between two packets: whole ones, after a packet
        /// that is only a header, and no more than Opus does without a full one (400 ms).
        fn left_out(w: &[Sent]) -> i64 {
            let gap = w[1].stamp - w[0].stamp - w[0].micros();
            let whole = gap > 0 && gap % FRAME_MICROS == 0 && gap <= 400_000;
            if whole && w[0].data.len() <= 2 {
                gap / FRAME_MICROS
            } else {
                0
            }
        }

        /// Lengths in samples of the stretches of sound a receiver decodes.
        fn heard(&self) -> Vec<usize> {
            let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
            let mut frame = [0f32; 2 * FRAME_SAMPLES * CHANNELS];
            let (mut at, mut stretches) = (0, Vec::<(usize, usize)>::new());
            for p in &self.sent {
                let n = decoder.decode_float(&p.data, &mut frame, false).unwrap();
                for i in 0..n {
                    if frame[i * CHANNELS].abs() < 0.03 {
                        continue;
                    }
                    match stretches.last_mut() {
                        Some((_, end)) if at + i - *end < 2 * FRAME_SAMPLES => *end = at + i,
                        _ => stretches.push((at + i, at + i)),
                    }
                }
                at += n;
            }
            stretches.iter().map(|(from, to)| to - from).collect()
        }

        /// Checks that every buffer of sound came through, with nothing between: `given` is the
        /// number of buffers in each stretch.
        fn all_heard(&self, given: &[usize]) {
            let heard = self.heard();
            assert_eq!(heard.len(), given.len(), "{heard:?}");
            for (samples, buffers) in heard.iter().zip(given) {
                let off = samples.abs_diff(buffers * FRAME_SAMPLES);
                assert!(off < FRAME_SAMPLES / 2, "{samples} from {buffers}");
            }
        }

        fn worst_lead(&self) -> (i64, i64) {
            let all = self.lead.iter().map(|l| l.1);
            (all.clone().min().unwrap(), all.max().unwrap())
        }
    }

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// 10 ms of a tone, because the encoder filters a constant out.
    fn tone(level: f32) -> Vec<f32> {
        (0..FRAME_SAMPLES * CHANNELS)
            .map(|i| ((i / CHANNELS) as f32 / 48.0 * std::f32::consts::TAU).sin() * level)
            .collect()
    }

    #[test]
    fn ten_minutes_of_sound_with_pauses_stay_on_real_time_without_a_step() {
        let mut rig = Rig::new();
        rig.wait(ms(503));
        let (mut i, mut given) = (0, vec![]);
        // What sound returns with counts to the stretch it starts.
        let mut before = 0;
        while rig.now < Duration::from_secs(600) {
            rig.run(ms(900 + u64::from(i % 7) * 13), PACKET, 0.1);
            given.push(rig.sound - before);
            before = rig.sound;
            // Windows sends 300 ms of silence before the device sleeps; a shorter pause keeps it
            // awake.
            rig.run(ms(if i % 4 == 0 { 80 } else { 300 }), PACKET, 0.0);
            if i % 4 != 0 {
                rig.wait(ms(200 + u64::from(i * 37 % 5_000)));
                // It wakes with one to three packets.
                rig.read(1 + i % 3, 0.1);
            }
            i += 1;
        }
        assert!(i > 150, "{i} pauses");
        assert_eq!(rig.steps(), []);
        // It would be 5 ms if sound never returned with more than one packet.
        let (low, high) = rig.worst_lead();
        assert!(low >= -10_000 && high <= 20_000, "{low} to {high} us");
        if rig.sound > before {
            given.push(rig.sound - before);
        }
        rig.run(ms(50), PACKET, 0.0);
        rig.all_heard(&given);
    }

    #[test]
    fn sound_returning_with_one_packet_gets_at_most_one_frame_in_front() {
        for wait in 500..515 {
            let mut rig = Rig::new();
            rig.wait(ms(wait));
            let before = rig.sent.len();
            rig.read(1, 0.1);
            let silence = rig.sent.len() - before - 1;
            assert!(silence <= 1, "{silence} frames");
            let lead = rig.lead[0].1;
            assert!((-5_001..=5_001).contains(&lead), "{lead} us");
        }
    }

    #[test]
    fn a_wake_burst_leaves_the_clock_ahead_only_until_the_next_silence() {
        for wait in 500..515 {
            let mut rig = Rig::new();
            rig.wait(ms(wait));
            // What the virtual device used for measuring does when it first starts.
            rig.read(3, 0.1);
            rig.now += ms(12);
            rig.read(2, 0.1);
            rig.now += ms(18);
            rig.read(1, 0.1);
            rig.run(ms(500), PACKET, 0.1);
            assert_eq!(rig.steps(), []);
            let settled = rig.lead.last().unwrap().1;
            assert!((0..=20_000).contains(&settled), "{settled} us");
            rig.run(ms(300), PACKET, 0.0);
            rig.run(ms(100), PACKET, 0.1);
            assert_eq!(rig.steps(), []);
            let settled = rig.lead.last().unwrap().1;
            assert!((0..10_000).contains(&settled), "{settled} us");
        }
    }

    #[test]
    fn a_short_stall_in_sound_changes_nothing() {
        let mut rig = Rig::new();
        rig.run(ms(1_000), PACKET, 0.1);
        let packets = rig.sent.len();
        // The capture thread stands still; Windows keeps the 100 ms.
        rig.now += ms(100);
        rig.read(10, 0.1);
        rig.run(ms(1_000), PACKET, 0.1);
        // The engine is late instead, and the loop finds nothing meanwhile.
        rig.wait(ms(50));
        rig.read(5, 0.1);
        rig.run(ms(1_000), PACKET, 0.1);
        assert_eq!(rig.steps(), []);
        assert_eq!(rig.sent.len(), rig.sound, "only sound was sent");
        assert!(rig.sent.len() > packets);
        assert_eq!(rig.worst_lead(), (0, 0));
    }

    #[test]
    fn a_stall_that_loses_sound_jumps_once_to_real_time() {
        let mut rig = Rig::new();
        rig.run(ms(1_000), PACKET, 0.1);
        rig.now += ms(400);
        // Only the last 100 ms fit the buffer.
        rig.read(10, 0.1);
        rig.run(ms(1_000), PACKET, 0.1);
        let steps = rig.steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!((steps[0].1 - 310_000).abs() <= 1, "{steps:?}");
        assert!(rig.lead.last().unwrap().1.abs() <= 1);
    }

    #[test]
    fn a_fast_card_is_corrected_in_the_pauses() {
        // 0.1% off, far more than a real one, with 200 ms of digital silence every 5 s.
        let mut rig = Rig::new();
        while rig.now < Duration::from_secs(120) {
            rig.run(ms(5_000), Duration::from_micros(9_990), 0.1);
            rig.run(ms(200), Duration::from_micros(9_990), 0.0);
        }
        assert_eq!(rig.steps(), []);
        let (low, high) = rig.worst_lead();
        assert!(low >= -16_000 && high <= 16_000, "{low} to {high} us");
    }

    #[test]
    fn a_slow_card_neither_jumps_nor_brings_extra_silence() {
        for seconds in [100, 300] {
            let mut rig = Rig::new();
            rig.run(
                Duration::from_secs(seconds),
                Duration::from_micros(10_010),
                0.1,
            );
            assert_eq!(rig.sent.len(), rig.sound);
            let behind = rig.lead.last().unwrap().1;
            assert!(behind <= -(seconds as i64) * 990, "{behind}");
            // What the receiver gets in a pause is as long as the pause, whether the card runs through
            // it or stops.
            for stops in [false, true] {
                let (at, sent) = (rig.now, rig.sent.len());
                if stops {
                    rig.wait(ms(1_000));
                } else {
                    rig.run(ms(1_000), PACKET, 0.0);
                }
                rig.run(ms(100), PACKET, 0.1);
                let real = (rig.now - at).as_millis() as i64 / 10;
                let extra = (rig.sent.len() - sent) as i64 - real;
                assert!((-1..=1).contains(&extra), "{extra} packets, stops {stops}");
            }
            assert_eq!(rig.steps(), []);
            // The lag is no reason to miss sound that is really lost.
            rig.now += ms(400);
            rig.read(10, 0.1);
            rig.run(ms(1_000), PACKET, 0.1);
            let steps = rig.steps();
            assert_eq!(steps.len(), 1, "{steps:?}");
            assert!((steps[0].1 - 310_000).abs() <= 11_000, "{steps:?}");
        }
    }

    /// Packets sent for each pause less those its time has room for, on a card that has fallen 150 ms
    /// behind. `pause` goes from sound to sound.
    fn surplus_after_drift(pauses: usize, pause: impl Fn(&mut Rig)) -> Vec<i64> {
        let mut rig = Rig::new();
        rig.run(Duration::from_secs(150), Duration::from_micros(10_010), 0.1);
        let (at, sent) = (rig.now, rig.sent.len());
        let surplus = (0..pauses)
            .map(|_| {
                pause(&mut rig);
                rig.run(ms(1_000), PACKET, 0.1);
                (rig.sent.len() - sent) as i64 - ((rig.now - at).as_millis() / 10) as i64
            })
            .collect();
        assert_eq!(rig.steps(), []);
        surplus
    }

    #[test]
    fn surplus_silence_is_taken_back_after_drift_too() {
        // Sound returns with three packets at once, two more than the silence left room for.
        let wakes = surplus_after_drift(20, |rig| {
            rig.wait(ms(500));
            rig.read(3, 0.1);
        });
        assert!(wakes.iter().all(|s| (-2..=3).contains(s)), "{wakes:?}");
        // The engine is so late that silence is sent for it, and then hands over all of it.
        let late = surplus_after_drift(20, |rig| {
            rig.wait(ms(90));
            rig.read(9, 0.1);
            rig.run(ms(1_000), PACKET, 0.1);
            rig.wait(ms(500));
            rig.read(1, 0.1);
        });
        assert!(late.iter().all(|s| (-2..=3).contains(s)), "{late:?}");
    }

    #[test]
    fn a_long_silence_is_as_long_for_the_receiver() {
        // Polls that do not divide a frame leave a remainder, which is not drift.
        for poll in [POLL, ms(7)] {
            let mut rig = Rig::new();
            rig.run(ms(1_000), PACKET, 0.1);
            rig.wait_polling(Duration::from_secs(300), poll);
            rig.run(ms(1_000), PACKET, 0.1);
            assert_eq!(rig.steps(), []);
            // Nine of ten frames are not sent.
            let left_out: i64 = rig.sent.windows(2).map(Rig::left_out).sum();
            assert!(left_out > 25_000, "{left_out} frames");
            let (low, high) = rig.worst_lead();
            assert!(
                low >= -12_000 && high <= 12_000,
                "{poll:?}: {low} to {high} us"
            );
        }
    }

    #[test]
    fn a_fast_card_runs_ahead_until_a_pause() {
        let mut fast = Rig::new();
        fast.run(Duration::from_secs(100), Duration::from_micros(9_990), 0.1);
        assert_eq!(fast.steps(), []);
        assert_eq!(fast.sent.len(), fast.sound);
        assert!(fast.lead.last().unwrap().1 > 90_000);
        // The first silence takes it all back.
        fast.run(ms(300), PACKET, 0.0);
        fast.run(ms(100), PACKET, 0.1);
        assert_eq!(fast.steps(), []);
        assert!(fast.lead.last().unwrap().1 < 10_000);
    }

    #[test]
    fn a_long_standstill_in_silence_sends_little_and_catches_up() {
        let mut rig = Rig::new();
        rig.wait(ms(500));
        let packets = rig.sent.len();
        rig.now += Duration::from_secs(5);
        rig.wait(ms(5));
        assert!(rig.sent.len() - packets <= 11);
        rig.wait(ms(500));
        rig.read(1, 0.1);
        assert_eq!(rig.steps().len(), 1);
        assert!(rig.lead[0].1.abs() <= 10_000, "{:?}", rig.lead);
    }

    #[test]
    fn frames_of_20_ms_and_a_switch_to_them_make_no_step() {
        for first in [10, 20] {
            let mut rig = Rig::new();
            rig.encoder.set_frame_ms(first).unwrap();
            let mut given = vec![];
            for i in 0..40 {
                if i == 20 {
                    // Half of a 20 ms frame may be waiting here.
                    rig.encoder.set_frame_ms(30 - first).unwrap();
                }
                rig.wait(ms(200 + i * 7));
                let before = rig.sound;
                rig.read(1 + i as u32 % 3, 0.1);
                rig.run(ms(300 + i % 2 * 10), PACKET, 0.1);
                given.push(rig.sound - before);
                rig.run(ms(300), PACKET, 0.0);
            }
            assert_eq!(rig.steps(), []);
            let lengths: Vec<i64> = rig.sent.iter().map(Sent::micros).collect();
            assert!(lengths.contains(&10_000) && lengths.contains(&20_000));
            let (low, high) = rig.worst_lead();
            assert!(low >= -10_000 && high <= 20_000, "{low} to {high} us");
            rig.all_heard(&given);
        }
    }

    #[test]
    fn what_a_resampler_holds_goes_out_at_the_start_of_the_silence() {
        let play = |tail: Vec<f32>| {
            let mut rig = Rig::new();
            rig.tail = tail;
            rig.wait(ms(500));
            assert_eq!(rig.flushes, 0, "there was no sound yet");
            for stretch in 1..=2 {
                rig.run(ms(100), PACKET, 0.1);
                rig.wait(ms(500));
                assert_eq!(rig.flushes, stretch);
            }
            assert_eq!(rig.steps(), []);
            rig
        };
        let without = play(vec![]);
        without.all_heard(&[10, 10]);
        // Far longer than a real one, so that it can be told from none.
        let with = play(tone(0.1));
        with.all_heard(&[11, 11]);
        // It takes the place of silence, and no time of its own.
        assert_eq!(with.sent.len(), without.sent.len());
    }

    #[test]
    fn sound_returns_without_the_end_of_the_last() {
        let mut converter = Converter::new(InputFormat {
            format: SampleFormat::F32,
            channels: 2,
            rate: 44_100,
        });
        let mut rig = Rig::new();
        rig.wait(ms(500));
        // Sound that breaks off at full level.
        let mut samples = vec![];
        converter.push(&0.5f32.to_le_bytes().repeat(441 * CHANNELS), &mut samples);
        rig.give(&samples, PACKET + converter.delay());
        rig.now += ms(100);
        let mut emit = keep(&mut rig.sent, rig.now);
        let flush = |tail: &mut Vec<f32>| converter.flush(tail);
        rig.pace
            .idle(&mut rig.encoder, rig.start + rig.now, flush, &mut emit)
            .unwrap();
        samples.clear();
        converter.push_silence(441, &mut samples);
        assert_eq!(samples.len(), FRAME_SAMPLES * CHANNELS);
        assert!(samples.iter().all(|s| *s == 0.0));
    }

    /// Sound with 40 pauses from a card at `rate` that hands over `frames` at a time. The same times
    /// for every card, and no silence so long that Opus leaves packets out.
    fn pauses_on_a_card(rate: u32, frames: usize) -> Rig {
        let mut rig = Rig::with_card(rate);
        let mut end = ms(503);
        rig.wait(end);
        for i in 0..40 {
            end += ms(300 + i % 7 * 13);
            rig.run_card(end, frames, 0.1);
            // Without silence from Windows the end of the sound is still in the resampler; a short
            // one keeps the device awake.
            let silence = [0, 80, 300][i as usize % 3];
            end += ms(silence);
            rig.run_card(end, frames, 0.0);
            if silence != 80 {
                end += ms(200 + i * 37 % 900);
                rig.wait(end - rig.now);
                rig.read_card(frames, 1 + i as u32 / 3 % 3, 0.1);
            }
        }
        rig.wait(ms(500));
        rig
    }

    #[test]
    fn a_resampled_card_keeps_time_through_many_pauses_as_one_at_48_khz_does() {
        let native = pauses_on_a_card(48_000, 480);
        // 448 frames are 487.6 samples, so part of a packet is always waiting there.
        for (rate, frames) in [(48_000, 480), (44_100, 441), (44_100, 448)] {
            let rig = pauses_on_a_card(rate, frames);
            assert_eq!(rig.steps(), [], "{rate} Hz, {frames}");
            assert!(rig.flushes > 20, "{} flushes", rig.flushes);
            let (low, high) = rig.worst_lead();
            assert!(
                low >= -10_000 && high <= 20_000,
                "{rate} Hz, {frames}: {low} to {high} us"
            );
            let packets = (rig.sent.len(), native.sent.len());
            assert!(packets.0.abs_diff(packets.1) <= 1, "{packets:?} packets");
            // These buffers are whole packets, and so is the silence, whatever the resampler still
            // gave out at the start of it.
            if frames != 448 {
                assert_eq!(rig.encoder.pending_samples(), 0, "{rate} Hz, {frames}");
            }
        }
    }

    /// The clock well ahead of real time, in silence.
    fn ahead() -> Rig {
        let mut rig = Rig::new();
        rig.wait(ms(500));
        rig.read(6, 0.1);
        rig.run(ms(30), PACKET, 0.0);
        let lead = -rig.pace.behind(&rig.encoder, rig.start + rig.now);
        assert!(lead >= 20_000, "{lead} us");
        rig
    }

    #[test]
    fn one_tiny_sample_is_sound_and_is_never_skipped() {
        let mut rig = ahead();
        let end = rig.encoder.clock_end().unwrap();
        rig.now += PACKET;
        let mut samples = [0.0; FRAME_SAMPLES * CHANNELS];
        rig.give(&samples, PACKET);
        assert_eq!(rig.encoder.clock_end(), Some(end), "silence is skipped");

        rig.now += PACKET;
        samples[333] = 1e-7;
        rig.give(&samples, PACKET);
        assert_eq!(rig.encoder.clock_end(), Some(end + 10_000));
    }

    #[test]
    fn silence_right_after_sound_goes_out_even_if_the_clock_is_ahead() {
        let mut rig = Rig::new();
        rig.wait(ms(500));
        rig.read(6, 0.1);
        let packets = rig.sent.len();
        rig.run(ms(30), PACKET, 0.0);
        assert_eq!(rig.sent.len(), packets + 3);
        rig.run(ms(10), PACKET, 0.0);
        assert_eq!(rig.sent.len(), packets + 3);
    }
}
