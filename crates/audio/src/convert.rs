//! Converts whatever the audio engine hands us into interleaved stereo f32 at 48 kHz, the only
//! format the Opus path uses.
//!
//! Resampling is the fallback here: Windows is asked for 48 kHz first, and only when it refuses do
//! we get the device's own rate (GOAL-50 D5). It is done with a windowed sinc, a low-pass filter
//! evaluated at each output sample's exact place between the input samples (`Sinc`). The linear
//! interpolation it replaces had no filter worth the name: 44.1 kHz sound came with images only
//! 9.4 dB down and 6.3 dB missing at 20 kHz, and everything a 96 kHz device plays above 24 kHz
//! folded back into the audible range at full strength.
//!
//! The filter looks as far ahead of an output sample as behind it, so what comes out is late by half
//! its length ([`Converter::delay`]): 0.73 ms from 44.1 kHz up, 1 ms at 32 kHz and 2 ms at 16 kHz.
//! It takes nothing else: no block has to fill up first, and every input frame that arrives gives
//! the output samples due by then, as many as the linear one gave. 48 kHz input is not filtered or
//! delayed at all.
//!
//! Measurement switch (GOAL-50 D5, G-D14): `WS_G50_RESAMPLE=old`, read once per process the first
//! time something needs resampling, restores the linear interpolation, and only that. Two things
//! around it stay new, worth about one input frame each: packet times allow for the delay (one
//! frame for the linear one), and when the device pauses, the resampler is emptied
//! ([`Converter::flush`]), so its last step towards zero comes out at the start of the silence
//! instead of in the first sound after it.

use std::f64::consts::PI;
use std::sync::OnceLock;
use std::time::Duration;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    /// 24-bit samples packed in 3 bytes.
    I24,
    /// 32-bit integer, also used for 24-bit-in-32 containers.
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::F32 | Self::I32 => 4,
            Self::I16 => 2,
            Self::I24 => 3,
        }
    }

    fn read(self, b: &[u8]) -> f32 {
        match self {
            Self::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Self::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            Self::I24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
            Self::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputFormat {
    pub format: SampleFormat,
    pub channels: usize,
    pub rate: u32,
}

impl InputFormat {
    pub fn frame_bytes(&self) -> usize {
        self.format.bytes() * self.channels
    }

    pub fn is_native(&self) -> bool {
        self.format == SampleFormat::F32 && self.channels == CHANNELS && self.rate == SAMPLE_RATE
    }
}

const MINUS_3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Folds one interleaved frame down to stereo.
fn downmix(frame: &[f32]) -> (f32, f32) {
    match frame.len() {
        0 => (0.0, 0.0),
        1 => (frame[0], frame[0]),
        6 | 8 => {
            let c = frame[2] * MINUS_3DB;
            let (mut l, mut r) = (
                frame[0] + c + frame[4] * MINUS_3DB,
                frame[1] + c + frame[5] * MINUS_3DB,
            );
            if frame.len() == 8 {
                l += frame[6] * MINUS_3DB;
                r += frame[7] * MINUS_3DB;
            }
            let norm = if frame.len() == 8 {
                1.0 / (1.0 + 3.0 * MINUS_3DB)
            } else {
                1.0 / (1.0 + 2.0 * MINUS_3DB)
            };
            (l * norm, r * norm)
        }
        _ => (frame[0], frame[1]),
    }
}

/// Whether the measurement switch `WS_G50_RESAMPLE=old` asks for the linear resampler (see the
/// module docs). Read once.
fn old_resampler() -> bool {
    static OLD: OnceLock<bool> = OnceLock::new();
    *OLD.get_or_init(|| {
        let old = old_from_switch(std::env::var("WS_G50_RESAMPLE").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_RESAMPLE old={old}");
        old
    })
}

/// The windowed sinc is used unless the switch says `old`.
fn old_from_switch(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("old"))
}

/// The resampler before GOAL-50, a straight line between neighbouring input frames, kept for
/// `WS_G50_RESAMPLE=old`.
struct Linear {
    /// Input frames per output frame.
    step: f64,
    /// Position of the next output frame, in input frames after `prev`.
    pos: f64,
    prev: (f32, f32),
}

impl Linear {
    fn new(rate: u32) -> Self {
        Self {
            step: rate as f64 / SAMPLE_RATE as f64,
            pos: 0.0,
            prev: (0.0, 0.0),
        }
    }

    fn push(&mut self, cur: (f32, f32), out: &mut Vec<f32>) {
        // Emit every output frame that falls between `prev` and `cur`.
        while self.pos < 1.0 {
            let t = self.pos as f32;
            out.push(self.prev.0 + (cur.0 - self.prev.0) * t);
            out.push(self.prev.1 + (cur.1 - self.prev.1) * t);
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.prev = cur;
    }

    /// See [`Converter::flush`].
    fn flush(&mut self, out: &mut Vec<f32>) {
        let pos = self.pos;
        self.push((0.0, 0.0), out);
        self.pos = pos;
    }
}

/// Input frames the filter reaches to each side at rates up to 48 kHz. Over that it takes more, in
/// proportion to the rate over [`HALF_RATE`], so that it stays as long in time as at 44.1 kHz.
const HALF_FRAMES: usize = 32;
const HALF_RATE: u64 = 44_100;
/// The most it reaches, whatever a device claims its rate is. 192 kHz takes 140.
const MAX_HALF_FRAMES: usize = 1024;
/// Shape of the Kaiser window: about 90 dB of attenuation, reached 2 kHz to each side of the cutoff
/// with the length above.
const KAISER_BETA: f64 = 9.0;
/// The cutoff for input over 48 kHz. With the 2 kHz above it, everything from 24 kHz up is gone
/// before it can fold, and up to 20 kHz nothing is lost.
const CUTOFF_HZ: f64 = 22_000.0;
/// Fractional positions the filter is tabulated at, at most. Enough for each output sample of every
/// common rate to have its own (44.1 kHz needs 160, 11.025 kHz all 640). For odd rates the two
/// nearest are blended, which costs an error over 100 dB down.
const MAX_PHASES: u64 = 640;
const OUT_RATE: u64 = SAMPLE_RATE as u64;

/// Windowed-sinc polyphase low-pass resampler.
///
/// The output sample at input position `p` is the input around `p` weighted by a sinc under a Kaiser
/// window. Positions between input frames repeat (every 160 output samples at 44.1 kHz), so the
/// weights are computed once, one row per position. Pushing a frame then only multiplies and adds;
/// it allocates nothing but room in the caller's buffer.
///
/// For input at or below 48 kHz the cutoff is the input's own Nyquist frequency, centred between a
/// tone and its first image, which are mirrored around it. At 44.1 kHz that keeps 20 kHz whole and
/// removes its image at 24.1 kHz.
struct Sinc {
    /// Input rate. One output frame advances `rate / OUT_RATE` input frames.
    rate: u64,
    /// Where the next output frame lies past the newest input frame, before the filter's delay, in
    /// input frames times `OUT_RATE`. A whole number, so it never drifts however long it runs.
    phase: u64,
    /// Rows in `table`, less one.
    phases: u64,
    /// Input frames the filter reaches to each side, and its delay.
    half: usize,
    /// `phases + 1` rows of `2 * half` weights, for the oldest input frame first. The last row is
    /// for a whole input frame past the first, so every row has one after it to blend with.
    table: Vec<f32>,
    /// The last `2 * half` input frames, each written twice that far apart, so that they always lie
    /// in one piece from `at` on.
    history: Vec<[f32; 2]>,
    /// Where the next input frame goes, which is where the oldest one is.
    at: usize,
}

impl Sinc {
    fn new(rate: u32) -> Self {
        let rate = u64::from(rate);
        let half = if rate > OUT_RATE {
            let scaled = (HALF_FRAMES as u64 * rate).div_ceil(HALF_RATE);
            scaled.min(MAX_HALF_FRAMES as u64) as usize
        } else {
            HALF_FRAMES
        };
        // The cutoff as a fraction of the input's Nyquist frequency.
        let cutoff = if rate > OUT_RATE {
            2.0 * CUTOFF_HZ / rate as f64
        } else {
            1.0
        };
        let phases = (OUT_RATE / gcd(rate, OUT_RATE)).min(MAX_PHASES);
        let taps = 2 * half;
        let mut table = Vec::with_capacity((phases as usize + 1) * taps);
        let mut row = vec![0f64; taps];
        for phase in 0..=phases {
            let ahead = phase as f64 / phases as f64;
            for (i, w) in row.iter_mut().enumerate() {
                // The filter is centred `half` frames before the output's place, so that it needs
                // no frame that has not arrived; frame `i` is this far from the centre.
                *w = kernel(half as f64 - 1.0 - i as f64 + ahead, half as f64, cutoff);
            }
            // Every row passes a constant level unchanged, so none adds a ripple of its own.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|w| (w / sum) as f32));
        }
        Self {
            rate,
            phase: 0,
            phases,
            half,
            table,
            history: vec![[0.0; 2]; 2 * taps],
            at: 0,
        }
    }

    fn push(&mut self, cur: (f32, f32), out: &mut Vec<f32>) {
        let taps = 2 * self.half;
        let frame = [cur.0, cur.1];
        self.history[self.at] = frame;
        self.history[self.at + taps] = frame;
        self.at = (self.at + 1) % taps;
        let recent = &self.history[self.at..self.at + taps];
        // Emit every output frame due before the next input frame.
        while self.phase < OUT_RATE {
            let place = self.phase * self.phases;
            let row = (place / OUT_RATE) as usize * taps;
            let blend = (place % OUT_RATE) as f32 / OUT_RATE as f32;
            let weights = &self.table[row..row + taps];
            let next = &self.table[row + taps..row + 2 * taps];
            let (mut l, mut r) = (0f32, 0f32);
            for ((x, a), b) in recent.iter().zip(weights).zip(next) {
                let w = a + (b - a) * blend;
                l += x[0] * w;
                r += x[1] * w;
            }
            out.extend_from_slice(&[l, r]);
            self.phase += self.rate;
        }
        self.phase -= OUT_RATE;
    }

    /// See [`Converter::flush`].
    fn flush(&mut self, out: &mut Vec<f32>) {
        let phase = self.phase;
        for _ in 0..2 * self.half {
            self.push((0.0, 0.0), out);
        }
        self.phase = phase;
    }
}

/// The filter before scaling: a sinc cutting off at `cutoff` times the input's Nyquist frequency,
/// `u` input frames from its centre, under a Kaiser window that ends at `half`.
fn kernel(u: f64, half: f64, cutoff: f64) -> f64 {
    let x = u / half;
    if x.abs() >= 1.0 {
        return 0.0;
    }
    let angle = PI * cutoff * u;
    let sinc = if angle.abs() < 1e-9 {
        1.0
    } else {
        angle.sin() / angle
    };
    sinc * bessel_i0(KAISER_BETA * (1.0 - x * x).sqrt())
}

/// The modified Bessel function of the first kind and order zero, by its power series.
fn bessel_i0(x: f64) -> f64 {
    let quarter = x * x / 4.0;
    let (mut term, mut sum, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-15 {
        term *= quarter / (k * k);
        sum += term;
        k += 1.0;
    }
    sum
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

enum Resampler {
    Linear(Linear),
    Sinc(Sinc),
}

/// Streaming converter: format, channel count, then resampling to 48 kHz if the input isn't.
pub struct Converter {
    input: InputFormat,
    /// `None` for input that is already at 48 kHz.
    resampler: Option<Resampler>,
}

impl Converter {
    /// `input.rate` must be non-zero.
    pub fn new(input: InputFormat) -> Self {
        if input.rate == SAMPLE_RATE {
            // Without reading the switch, which has nothing to choose here.
            return Self::with_resampler(input, false);
        }
        let old = old_resampler();
        let converter = Self::with_resampler(input, old);
        tracing::info!(
            from = input.rate,
            to = SAMPLE_RATE,
            filter = if old { "linear" } else { "sinc" },
            delay_ms = converter.delay().as_secs_f64() * 1000.0,
            "resampling audio"
        );
        converter
    }

    /// [`Self::new`] with the resampler chosen by `old` instead of the measurement switch.
    fn with_resampler(input: InputFormat, old: bool) -> Self {
        assert!(input.rate > 0, "sample rate must be non-zero");
        let resampler = match (input.rate, old) {
            (SAMPLE_RATE, _) => None,
            (rate, true) => Some(Resampler::Linear(Linear::new(rate))),
            (rate, false) => Some(Resampler::Sinc(Sinc::new(rate))),
        };
        Self { input, resampler }
    }

    pub fn input(&self) -> InputFormat {
        self.input
    }

    /// How late sound comes out: the first sample a push gives was in the input this long before
    /// the first one pushed. Zero for 48 kHz input.
    pub fn delay(&self) -> Duration {
        let frames = match &self.resampler {
            None => 0,
            Some(Resampler::Linear(_)) => 1,
            Some(Resampler::Sinc(r)) => r.half,
        };
        Duration::from_secs_f64(frames as f64 / f64::from(self.input.rate))
    }

    /// Converts whole frames from `bytes` and appends stereo samples to `out`.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<f32>) {
        let fb = self.input.frame_bytes();
        let sb = self.input.format.bytes();
        let mut frame = [0f32; 8];
        let channels = self.input.channels.min(frame.len());
        for chunk in bytes.chunks_exact(fb) {
            for (c, s) in frame.iter_mut().take(channels).enumerate() {
                *s = self.input.format.read(&chunk[c * sb..]);
            }
            self.push_frame(downmix(&frame[..channels]), out);
        }
    }

    /// Appends `frames` input frames' worth of silence, keeping the resampler continuous.
    pub fn push_silence(&mut self, frames: usize, out: &mut Vec<f32>) {
        for _ in 0..frames {
            self.push_frame((0.0, 0.0), out);
        }
    }

    /// Appends what the resampler still holds of the last sound, up to twice [`Self::delay`] long,
    /// for when silence that does not come through here follows. Otherwise it would come out in
    /// front of the next sound. Counts as no input: later pushes give as many samples as without
    /// it. Nothing for 48 kHz input.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        match &mut self.resampler {
            None => {}
            Some(Resampler::Linear(r)) => r.flush(out),
            Some(Resampler::Sinc(r)) => r.flush(out),
        }
    }

    fn push_frame(&mut self, frame: (f32, f32), out: &mut Vec<f32>) {
        match &mut self.resampler {
            None => out.extend_from_slice(&[frame.0, frame.1]),
            Some(Resampler::Linear(r)) => r.push(frame, out),
            Some(Resampler::Sinc(r)) => r.push(frame, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn native_format_passes_through() {
        let mut c = Converter::new(InputFormat {
            format: SampleFormat::F32,
            channels: 2,
            rate: 48_000,
        });
        let mut out = vec![];
        c.push(&f32_bytes(&[0.5, -0.5, 0.25, -0.25]), &mut out);
        assert_eq!(out, [0.5, -0.5, 0.25, -0.25]);
    }

    #[test]
    fn integer_formats_scale_to_unit_range() {
        assert_eq!(SampleFormat::I16.read(&i16::MIN.to_le_bytes()), -1.0);
        assert_eq!(SampleFormat::I16.read(&16384i16.to_le_bytes()), 0.5);
        assert_eq!(SampleFormat::I24.read(&[0x00, 0x00, 0x40]), 0.5);
        assert_eq!(SampleFormat::I24.read(&[0x00, 0x00, 0x80]), -1.0);
        assert_eq!(SampleFormat::I32.read(&(1i32 << 30).to_le_bytes()), 0.5);
    }

    #[test]
    fn mono_is_duplicated_and_surround_folds_down() {
        assert_eq!(downmix(&[0.3]), (0.3, 0.3));
        let (l, r) = downmix(&[1.0, 0.0, 0.0, 0.9, 0.0, 0.0]);
        assert!(l > 0.0 && r == 0.0, "LFE is dropped, front left stays left");
        let (l, r) = downmix(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
        assert!(
            (l - 1.0).abs() < 1e-6 && (r - 1.0).abs() < 1e-6,
            "full-scale 7.1 does not clip"
        );
    }

    #[test]
    fn resamples_44k1_to_48k() {
        let input = InputFormat {
            format: SampleFormat::F32,
            channels: 2,
            rate: 44_100,
        };
        let mut c = Converter::new(input);
        let mut out = vec![];
        let mut n = 0u32;
        for _ in 0..10 {
            let samples: Vec<f32> = (0..4410)
                .flat_map(|_| {
                    let v = (n as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 44_100.0).sin();
                    n += 1;
                    [v, v]
                })
                .collect();
            c.push(&f32_bytes(&samples), &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_995..=48_002).contains(&frames), "got {frames} frames");
        // Filtered values track a full-scale 1 kHz sine: the filter's ripple (90 dB down) and
        // rounding may take a peak a hair over 1, but no more.
        assert!(out.iter().all(|s| s.abs() <= 1.001));
        let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.95);
    }

    /// Rates the resampler has to be right at, all but the last with a row of the table for every
    /// output sample.
    const RATES: [u32; 8] = [
        11_025, 16_000, 32_000, 44_100, 88_200, 96_000, 192_000, 44_056,
    ];
    const AMPLITUDE: f64 = 0.5;

    fn stereo(rate: u32) -> InputFormat {
        InputFormat {
            format: SampleFormat::F32,
            channels: 2,
            rate,
        }
    }

    /// `frames` frames of a sine at `hz`, the right channel a quarter turn ahead of the left.
    fn sine(rate: u32, hz: f64, frames: u32) -> Vec<u8> {
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let (s, c) = (2.0 * PI * hz * f64::from(i) / f64::from(rate)).sin_cos();
                [(AMPLITUDE * s) as f32, (AMPLITUDE * c) as f32]
            })
            .collect();
        f32_bytes(&samples)
    }

    /// The left channel of a sine put through the resampler, without the start, where the filter
    /// is still partly over the silence before it. Also the index of the first sample kept.
    fn resampled(rate: u32, hz: f64, old: bool) -> (usize, Vec<f64>) {
        let mut c = Converter::with_resampler(stereo(rate), old);
        let mut out = vec![];
        c.push(&sine(rate, hz, rate / 5), &mut out);
        let skip = (2.0 * c.delay().as_secs_f64() * 48_000.0).ceil() as usize + 2;
        let left = out.iter().step_by(2).skip(skip).map(|&v| f64::from(v));
        (skip, left.collect())
    }

    /// Power of `v` relative to the input sine's, in dB.
    fn level(v: impl Iterator<Item = f64>) -> f64 {
        let (n, sum) = v.fold((0u32, 0f64), |(n, sum), v| (n + 1, sum + v * v));
        let relative = sum / f64::from(n) / (AMPLITUDE * AMPLITUDE / 2.0);
        10.0 * relative.max(1e-20).log10()
    }

    /// Gain at the sine's own frequency, from a least-squares fit, and the level of everything
    /// else, the images and aliases. As `examples/audio-quality` measures them.
    fn gain_and_alias(rate: u32, hz: f64, old: bool) -> (f64, f64) {
        let (skip, body) = resampled(rate, hz, old);
        let basis = |i: usize| (2.0 * PI * hz * (i + skip) as f64 / 48_000.0).sin_cos();
        let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for (i, &y) in body.iter().enumerate() {
            let (s, c) = basis(i);
            ss += s * s;
            cc += c * c;
            sc += s * c;
            ys += y * s;
            yc += y * c;
        }
        let det = ss * cc - sc * sc;
        let (a, b) = ((ys * cc - yc * sc) / det, (yc * ss - ys * sc) / det);
        let fit = |i: usize| {
            let (s, c) = basis(i);
            a * s + b * c
        };
        (
            level((0..body.len()).map(fit)),
            level(body.iter().enumerate().map(|(i, y)| y - fit(i))),
        )
    }

    #[test]
    fn the_audible_range_passes_whole_and_without_images() {
        let cases: [(u32, &[f64]); 7] = [
            (44_100, &[100.0, 1_000.0, 10_000.0, 18_000.0, 20_000.0]),
            (88_200, &[1_000.0, 20_000.0]),
            (96_000, &[1_000.0, 20_000.0]),
            (192_000, &[1_000.0, 20_000.0]),
            // Up to 0.9 of what the input can carry.
            (32_000, &[1_000.0, 14_400.0]),
            (16_000, &[1_000.0, 7_200.0]),
            // Blended between rows.
            (44_056, &[1_000.0, 20_000.0]),
        ];
        for (rate, tones) in cases {
            for &hz in tones {
                let (gain, alias) = gain_and_alias(rate, hz, false);
                assert!(gain.abs() < 0.05, "{hz} Hz from {rate}: gain {gain:.3} dB");
                assert!(alias < -80.0, "{hz} Hz from {rate}: alias {alias:.1} dB");
            }
        }
    }

    #[test]
    fn what_48_khz_cannot_carry_does_not_fold_back() {
        let cases: [(u32, &[f64]); 3] = [
            (88_200, &[25_000.0, 30_000.0, 43_000.0]),
            (96_000, &[25_000.0, 30_000.0, 36_000.0, 44_000.0]),
            (192_000, &[25_000.0, 47_000.0, 90_000.0]),
        ];
        for (rate, tones) in cases {
            for &hz in tones {
                let alias = level(resampled(rate, hz, false).1.into_iter());
                assert!(alias < -80.0, "{hz} Hz from {rate}: {alias:.1} dB");
            }
        }
    }

    /// The baseline of GOAL-50 D5, which also shows the measurements above can fail.
    #[test]
    fn the_old_switch_gives_the_linear_resampler() {
        let (gain, alias) = gain_and_alias(44_100, 20_000.0, true);
        assert!((gain + 6.34).abs() < 0.1, "gain {gain:.2} dB");
        assert!((alias + 9.4).abs() < 0.2, "alias {alias:.2} dB");
        let folded = level(resampled(96_000, 36_000.0, true).1.into_iter());
        assert!(folded.abs() < 0.1, "36 kHz folds at {folded:.2} dB");

        assert!(old_from_switch(Some(" OLD ")));
        assert!(!old_from_switch(Some("new")));
        assert!(!old_from_switch(None));
    }

    #[test]
    fn output_is_late_by_the_stated_delay_and_no_more() {
        for rate in RATES {
            let hz = 1_000.0;
            let delay = Converter::with_resampler(stereo(rate), false)
                .delay()
                .as_secs_f64();
            let (skip, body) = resampled(rate, hz, false);
            // An error of 1 us in the delay would leave -44 dB.
            let error = level(body.iter().enumerate().map(|(i, y)| {
                let at = (i + skip) as f64 / 48_000.0 - delay;
                y - AMPLITUDE * (2.0 * PI * hz * at).sin()
            }));
            assert!(error < -70.0, "{rate}: {error:.1} dB");
            if rate >= 44_100 {
                assert!(delay < 0.000_75, "{rate}: {delay} s");
            }
        }
        let native = Converter::new(stereo(48_000));
        assert_eq!(native.delay(), Duration::ZERO);
    }

    #[test]
    fn how_the_input_is_cut_up_makes_no_difference() {
        for rate in RATES {
            let bytes = sine(rate, 1_000.0, rate / 20);
            let mut whole = vec![];
            Converter::with_resampler(stereo(rate), false).push(&bytes, &mut whole);
            let mut c = Converter::with_resampler(stereo(rate), false);
            let mut pieces = vec![];
            let mut rest = &bytes[..];
            // 1 to 700 frames at a time.
            for frames in [1usize, 441, 3, 700, 64, 2].into_iter().cycle() {
                let (now, later) = rest.split_at((frames * 8).min(rest.len()));
                c.push(now, &mut pieces);
                rest = later;
                if rest.is_empty() {
                    break;
                }
            }
            assert!(whole == pieces, "{rate}");
        }
    }

    #[test]
    fn gives_exactly_the_samples_the_input_lasts() {
        for rate in RATES {
            let mut c = Converter::with_resampler(stereo(rate), false);
            let mut out = vec![];
            let mut frames = 0u64;
            // A second in uneven buffers, with silence among them.
            while frames < u64::from(rate) {
                c.push(&[0u8; 8 * 441], &mut out);
                c.push_silence(100, &mut out);
                frames += 541;
                let due = (frames * 48_000).div_ceil(u64::from(rate));
                assert_eq!(out.len() as u64, 2 * due, "{rate} after {frames} frames");
            }
        }
    }

    #[test]
    fn a_flush_gives_the_end_of_the_sound_and_leaves_nothing_of_it() {
        for (rate, old) in RATES.into_iter().flat_map(|r| [(r, false), (r, true)]) {
            let sound = sine(rate, 1_000.0, 1_001);
            let mut c = Converter::with_resampler(stereo(rate), old);
            c.push(&sound, &mut vec![]);
            let mut tail = vec![];
            c.flush(&mut tail);
            // The same as from silence pushed instead.
            let mut pushed = Converter::with_resampler(stereo(rate), old);
            pushed.push(&sound, &mut vec![]);
            let length = (2.0 * c.delay().as_secs_f64() * f64::from(rate)).round() as usize;
            let mut silence = vec![];
            pushed.push_silence(length, &mut silence);
            let (start, rest) = silence.split_at(tail.len());
            assert!(start == tail, "{rate}, old {old}");
            assert!(rest.iter().all(|&s| s == 0.0), "{rate}, old {old}");
            // The linear one may have no sample due in its one frame.
            assert!(old || tail.iter().any(|s| s.abs() > 0.1), "{rate}");
            // It has to fit the first 10 ms of the silence.
            assert!(tail.len() <= 2 * 480, "{rate}: {}", tail.len());

            // The next sound comes out as if there had been only silence, at the same places.
            let mut quiet = Converter::with_resampler(stereo(rate), old);
            quiet.push_silence(1_001, &mut vec![]);
            let (mut after, mut expected) = (vec![], vec![]);
            c.push(&sound, &mut after);
            quiet.push(&sound, &mut expected);
            assert!(after == expected, "{rate}, old {old}");
        }
        let mut native = Converter::new(stereo(SAMPLE_RATE));
        native.push(&sine(SAMPLE_RATE, 1_000.0, 480), &mut vec![]);
        let mut tail = vec![];
        native.flush(&mut tail);
        assert!(tail.is_empty());
    }

    #[test]
    fn silence_after_sound_becomes_exact_silence() {
        for rate in RATES {
            let mut c = Converter::with_resampler(stereo(rate), false);
            let mut out = vec![];
            c.push(&sine(rate, 1_000.0, 1_000), &mut out);
            // Until the sound has left the filter.
            let length = (2.0 * c.delay().as_secs_f64() * f64::from(rate)).round() as usize;
            c.push_silence(length, &mut out);
            out.clear();
            c.push_silence(1_000, &mut out);
            assert!(!out.is_empty() && out.iter().all(|&s| s == 0.0), "{rate}");
        }
    }

    #[test]
    fn mono_resamples_like_both_channels_of_stereo() {
        let mono = InputFormat {
            format: SampleFormat::I16,
            channels: 1,
            rate: 44_100,
        };
        let samples: Vec<i16> = (0..2_000i32).map(|i| (i * 7919 % 20_000) as i16).collect();
        let one: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let two: Vec<u8> = samples
            .iter()
            .flat_map(|s| [s.to_le_bytes(), s.to_le_bytes()].concat())
            .collect();
        let (mut from_mono, mut from_stereo) = (vec![], vec![]);
        Converter::with_resampler(mono, false).push(&one, &mut from_mono);
        let both = InputFormat {
            channels: 2,
            ..mono
        };
        Converter::with_resampler(both, false).push(&two, &mut from_stereo);
        assert!(from_mono == from_stereo);
        assert!(from_mono.chunks_exact(2).all(|f| f[0] == f[1]));
        assert!(from_mono.iter().any(|&s| s.abs() > 0.1));
    }
}
