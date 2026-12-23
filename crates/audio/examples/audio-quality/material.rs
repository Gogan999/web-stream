//! Test signals: generated ones, the same on every run, and WAV files.

use std::f64::consts::TAU;
use std::path::Path;

use ws_audio::convert::{Converter, InputFormat, SampleFormat};

use crate::Error;

const RATE: f64 = 48_000.0;
/// Four seconds.
const FRAMES: usize = 192_000;

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// SplitMix64.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// In `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// In `[-1, 1)`.
    pub fn uniform(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

pub struct Item {
    pub name: String,
    pub samples: Vec<f32>,
}

fn stereo(name: &str, mut at: impl FnMut(usize, f64) -> (f64, f64)) -> Item {
    let samples = (0..FRAMES)
        .flat_map(|i| {
            let (l, r) = at(i, i as f64 / RATE);
            [l.clamp(-1.0, 1.0) as f32, r.clamp(-1.0, 1.0) as f32]
        })
        .collect();
    Item {
        name: name.into(),
        samples,
    }
}

fn chord() -> Item {
    // A major chord with a note per place in the stereo field, struck again every second.
    let notes = [(220.0, 0.2), (277.18, 0.8), (329.63, 0.35), (440.0, 0.65)];
    stereo("chord", |_, t| {
        let envelope = (-1.5 * (t % 1.0)).exp() * ((t % 1.0) / 0.005).min(1.0);
        let (mut l, mut r) = (0.0, 0.0);
        for (hz, pan) in notes {
            let v: f64 = (1..=16)
                .map(|h| (TAU * hz * h as f64 * t).sin() / h as f64)
                .sum();
            l += v * (1.0 - pan);
            r += v * pan;
        }
        (0.2 * envelope * l, 0.2 * envelope * r)
    })
}

fn castanets() -> Item {
    let mut rng = Rng::new(1);
    let mut last = 0.0;
    stereo("castanets", |i, t| {
        // A click every 250 ms, alternating sides: differenced noise with a 2 ms decay.
        let since = (i % 12_000) as f64 / RATE;
        let noise = rng.uniform();
        let v = 0.45 * (noise - last) * (-since / 0.002).exp()
            + 0.2 * (TAU * 2500.0 * t).sin() * (-since / 0.004).exp();
        last = noise;
        let pan = if (i / 12_000) % 2 == 0 { 0.25 } else { 0.75 };
        (v * (1.0 - pan), v * pan)
    })
}

fn noise_bursts() -> Item {
    let mut rng = Rng::new(2);
    // Independent channels, 200 ms on and 200 ms off.
    stereo("wide-noise", |i, _| {
        let (l, r) = (rng.uniform(), rng.uniform());
        let on = if (i / 9600) % 2 == 0 { 0.3 } else { 0.0 };
        (on * l, on * r)
    })
}

/// A two-pole resonator, unity gain at its peak or close to it.
#[derive(Default)]
struct Resonator(f64, f64);

impl Resonator {
    fn run(&mut self, x: f64, hz: f64, bandwidth: f64) -> f64 {
        let r = (-TAU / 2.0 * bandwidth / RATE).exp();
        let c = 2.0 * r * (TAU * hz / RATE).cos();
        let y = (1.0 - r) * x + c * self.0 - r * r * self.1;
        (self.0, self.1) = (y, self.0);
        y
    }
}

fn speech() -> Item {
    const VOWELS: [[f64; 3]; 5] = [
        [730.0, 1090.0, 2440.0],
        [270.0, 2290.0, 3010.0],
        [300.0, 870.0, 2240.0],
        [530.0, 1840.0, 2480.0],
        [570.0, 840.0, 2410.0],
    ];
    let mut rng = Rng::new(3);
    let mut formants: [Resonator; 3] = Default::default();
    let mut fricative = Resonator::default();
    let mut phase = 0.0;
    stereo("speech", |_, t| {
        // Syllables of 250 ms: 60 ms of fricative, then a vowel.
        let syllable = (t / 0.25) as usize;
        let into = t % 0.25;
        let noise = rng.uniform();
        phase += (130.0 + 40.0 * (TAU * 0.7 * t).sin()) / RATE;
        let pulse = if phase >= 1.0 {
            phase -= 1.0;
            40.0
        } else {
            0.0
        };
        let vowel = VOWELS[syllable * 3 % VOWELS.len()];
        let voiced = into >= 0.06;
        let envelope = if voiced {
            ((into - 0.06) / 0.02).min((0.25 - into) / 0.04).min(1.0)
        } else {
            0.0
        };
        let mut v = 0.0;
        for (i, f) in formants.iter_mut().enumerate() {
            v += f.run(pulse * envelope, vowel[i], 90.0 + 40.0 * i as f64) / (i + 1) as f64;
        }
        let hiss = fricative.run(if voiced { 0.0 } else { noise }, 5500.0, 2000.0);
        let v = 0.9 * v + 0.5 * hiss;
        (v, v)
    })
}

fn game_mix() -> Item {
    let mut rng = Rng::new(4);
    let (mut rumble, mut wind_l, mut wind_r) = (0.0, 0.0, 0.0);
    stereo("game-mix", |_, t| {
        // Engine, wind, footsteps, a sweeping shot, an explosion and an interface chime.
        let engine_hz = 70.0 + 20.0 * (TAU * 0.3 * t).sin();
        let engine: f64 = (1..=20)
            .map(|h| (TAU * engine_hz * h as f64 * t).sin() / h as f64)
            .sum::<f64>()
            * 0.08;
        wind_l += 0.08 * (rng.uniform() - wind_l);
        wind_r += 0.08 * (rng.uniform() - wind_r);
        let step = t % 0.45;
        let footstep = 0.3 * rng.uniform() * (-step / 0.015).exp();
        let side = if (t / 0.45) as usize % 2 == 0 {
            0.3
        } else {
            0.7
        };
        let shot_at = t % 1.3;
        let shot = 0.2
            * (TAU * (3000.0 * shot_at - 4000.0 * shot_at * shot_at)).sin()
            * (-shot_at / 0.08).exp();
        rumble += 0.03 * (rng.uniform() - rumble);
        let boom = if t >= 2.0 {
            2.0 * rumble * (-(t - 2.0) / 0.5).exp()
        } else {
            0.0
        };
        let chime = if (3.0..3.4).contains(&t) {
            0.1 * ((TAU * 1760.0 * t).sin() + (TAU * 2637.0 * t).sin())
        } else {
            0.0
        };
        (
            engine + 0.4 * wind_l + footstep * (1.0 - side) + shot * 0.8 + boom + chime,
            engine + 0.4 * wind_r + footstep * side + shot * 0.2 + boom + chime,
        )
    })
}

fn full_scale() -> Item {
    // Over-driven and hard-clipped, as a game at maximum volume can be.
    stereo("full-scale", |_, t| {
        let v = |a: f64, b: f64| 1.4 * (TAU * a * t).sin() + 0.5 * (TAU * b * t).sin();
        (v(110.0, 1760.0), v(164.81, 2637.0))
    })
}

pub fn generated() -> Vec<Item> {
    vec![
        chord(),
        castanets(),
        noise_bursts(),
        speech(),
        game_mix(),
        full_scale(),
    ]
}

/// Reads a PCM or float WAV file, converted to 48 kHz stereo the way the host would.
pub fn wav(path: &Path) -> Result<Item, Error> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("{} is not a WAV file", path.display()).into());
    }
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let (mut input, mut at) = (None, 12);
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32_at(&bytes, at + 4) as usize;
        let body = &bytes[at + 8..bytes.len().min(at + 8 + size)];
        if id == b"fmt " && body.len() >= 16 {
            // 0xfffe is WAVE_FORMAT_EXTENSIBLE, with the real tag in the sub-format.
            let tag = match u16_at(body, 0) {
                0xfffe if body.len() >= 26 => u16_at(body, 24),
                tag => tag,
            };
            let format = match (tag, u16_at(body, 14)) {
                (1, 16) => SampleFormat::I16,
                (1, 24) => SampleFormat::I24,
                (1, 32) => SampleFormat::I32,
                (3, 32) => SampleFormat::F32,
                other => return Err(format!("unsupported WAV format {other:?}").into()),
            };
            let channels = usize::from(u16_at(body, 2));
            let rate = u32_at(body, 4);
            if channels == 0 || channels > 8 || rate == 0 {
                return Err(
                    format!("unsupported WAV layout: {channels} channels at {rate} Hz").into(),
                );
            }
            input = Some(InputFormat {
                format,
                channels,
                rate,
            });
        } else if id == b"data" {
            let Some(input) = input else {
                return Err("WAV data before its format".into());
            };
            let mut samples = vec![];
            Converter::new(input).push(body, &mut samples);
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            return Ok(Item {
                name: name.into_owned(),
                samples,
            });
        }
        at += 8 + size + size % 2;
    }
    Err(format!("no audio data in {}", path.display()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_16_bit_mono_wav_becomes_48k_stereo() {
        let data: Vec<u8> = [0i16, 16384, -16384]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut file = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        file.extend(16u32.to_le_bytes());
        for v in [1u16, 1] {
            file.extend(v.to_le_bytes());
        }
        for v in [48_000u32, 96_000] {
            file.extend(v.to_le_bytes());
        }
        for v in [2u16, 16] {
            file.extend(v.to_le_bytes());
        }
        file.extend(b"data");
        file.extend((data.len() as u32).to_le_bytes());
        file.extend(&data);
        let path = std::env::temp_dir().join(format!("ws-audio-{}.wav", std::process::id()));
        std::fs::write(&path, file).unwrap();
        let item = wav(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(item.unwrap().samples, [0.0, 0.0, 0.5, 0.5, -0.5, -0.5]);
    }
}
