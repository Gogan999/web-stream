//! Objective scores of a decoded signal against its reference: SNR, log-spectral distance and a
//! noise-to-mask ratio.
//!
//! The NMR model is an approximation, not PEAQ: the error spectrum is compared, in 1-Bark bands of
//! 2048-sample Hann frames, with a mask made from the reference's band energies (spread -27 dB/Bark
//! downwards and -10 dB/Bark upwards, lowered by 12 dB) and floored at the absolute threshold of
//! hearing, taking a full-scale sine as 96 dB SPL. It has no temporal masking, no tonality estimate
//! and no binaural model.
//!
//! The threshold in quiet forgives any error below it, which assumes playback at the level above and
//! no louder, so absolute NMR reads optimistic. Compare runs with each other rather than with 0 dB.

use std::f64::consts::PI;

use ws_audio::convert::{CHANNELS, SAMPLE_RATE};

const N: usize = 2048;
const HOP: usize = N / 2;
const BINS: usize = N / 2 + 1;
/// Mean square of a full-scale sine, and the level it is taken to play at.
const FULL_SCALE_POWER: f64 = 0.5;
const FULL_SCALE_SPL: f64 = 96.0;
const MASK_OFFSET_DB: f64 = 12.0;
const TOP_HZ: f64 = 20_000.0;

/// What identical signals score.
pub const PERFECT_SNR_DB: f64 = 150.0;
pub const PERFECT_NMR_DB: f64 = -100.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct Scores {
    pub snr_db: f64,
    pub lsd_db: f64,
    pub nmr_db: f64,
    /// Share of frames, in percent, with the error above the mask in at least one band.
    pub disturbed_pct: f64,
}

impl Scores {
    pub fn mean(all: &[Scores]) -> Scores {
        let n = all.len().max(1) as f64;
        let avg = |f: fn(&Scores) -> f64| all.iter().map(f).sum::<f64>() / n;
        Scores {
            snr_db: avg(|s| s.snr_db),
            lsd_db: avg(|s| s.lsd_db),
            nmr_db: avg(|s| s.nmr_db),
            disturbed_pct: avg(|s| s.disturbed_pct),
        }
    }
}

fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let (s, c) = (-2.0 * PI / len as f64).sin_cos();
        for start in (0..n).step_by(len) {
            let (mut wr, mut wi) = (1.0, 0.0);
            for a in start..start + len / 2 {
                let b = a + len / 2;
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                (re[a], im[a]) = (re[a] + tr, im[a] + ti);
                (wr, wi) = (wr * c - wi * s, wr * s + wi * c);
            }
        }
        len *= 2;
    }
}

/// One-sided power spectra of one channel, scaled so that a frame's bins add up to its mean square.
fn spectra(interleaved: &[f32], channel: usize, window: &[f64]) -> Vec<Vec<f64>> {
    let frames = interleaved.len() / CHANNELS;
    let norm = N as f64 * window.iter().map(|w| w * w).sum::<f64>();
    (0..frames)
        .step_by(HOP)
        .map(|start| {
            let mut re = [0.0; N];
            let mut im = [0.0; N];
            for (i, v) in re.iter_mut().enumerate().take(frames - start) {
                *v = f64::from(interleaved[(start + i) * CHANNELS + channel]) * window[i];
            }
            fft(&mut re, &mut im);
            (0..BINS)
                .map(|k| {
                    let sides = if k == 0 || k == N / 2 { 1.0 } else { 2.0 };
                    sides * (re[k] * re[k] + im[k] * im[k]) / norm
                })
                .collect()
        })
        .collect()
}

fn bark(hz: f64) -> f64 {
    13.0 * (0.00076 * hz).atan() + 3.5 * (hz / 7500.0).powi(2).atan()
}

/// Terhardt's approximation of the threshold in quiet, in dB SPL.
fn threshold_in_quiet(hz: f64) -> f64 {
    let k = hz.max(20.0) / 1000.0;
    3.64 * k.powf(-0.8) - 6.5 * (-0.6 * (k - 3.3).powi(2)).exp() + 0.001 * k.powi(4)
}

fn db(power: f64) -> f64 {
    10.0 * power.log10()
}

fn undb(db: f64) -> f64 {
    10f64.powf(db / 10.0)
}

/// A reference signal with the spectra and masks every comparison against it needs.
pub struct Reference {
    samples: Vec<f32>,
    window: Vec<f64>,
    /// Bins of each Bark band.
    bands: Vec<std::ops::Range<usize>>,
    /// Per channel, per frame.
    spectra: [Vec<Vec<f64>>; CHANNELS],
    masks: [Vec<Vec<f64>>; CHANNELS],
}

impl Reference {
    /// `samples` are interleaved stereo at 48 kHz.
    pub fn new(samples: Vec<f32>) -> Self {
        let window: Vec<f64> = (0..N)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / N as f64).cos())
            .collect();
        let hz = |k: usize| k as f64 * f64::from(SAMPLE_RATE) / N as f64;
        let mut bands: Vec<std::ops::Range<usize>> = vec![];
        let mut start = 1;
        for k in 2..BINS {
            let done = hz(k) > TOP_HZ;
            if done || bark(hz(k)).floor() != bark(hz(start)).floor() {
                bands.push(start..k);
                start = k;
            }
            if done {
                break;
            }
        }
        let quiet: Vec<f64> = bands
            .iter()
            .map(|b| {
                b.clone()
                    .map(|k| FULL_SCALE_POWER * undb(threshold_in_quiet(hz(k)) - FULL_SCALE_SPL))
                    .sum()
            })
            .collect();
        let centre: Vec<f64> = bands
            .iter()
            .map(|b| (bark(hz(b.start)) + bark(hz(b.end - 1))) / 2.0)
            .collect();

        let spectra: [Vec<Vec<f64>>; CHANNELS] =
            std::array::from_fn(|c| spectra(&samples, c, &window));
        let masks = std::array::from_fn(|c| {
            spectra[c]
                .iter()
                .map(|frame| {
                    let energy: Vec<f64> = bands
                        .iter()
                        .map(|b| frame[b.clone()].iter().sum())
                        .collect();
                    (0..bands.len())
                        .map(|to| {
                            let spread: f64 = (0..bands.len())
                                .map(|from| {
                                    let dz = centre[to] - centre[from];
                                    let slope = if dz < 0.0 { 27.0 } else { 10.0 };
                                    energy[from] * undb(-slope * dz.abs())
                                })
                                .sum();
                            (spread * undb(-MASK_OFFSET_DB)).max(quiet[to])
                        })
                        .collect()
                })
                .collect()
        });
        Self {
            samples,
            window,
            bands,
            spectra,
            masks,
        }
    }

    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Scores `decoded`, which must be time-aligned with the reference and as long.
    pub fn score(&self, decoded: &[f32]) -> Scores {
        assert_eq!(decoded.len(), self.samples.len());
        let error: Vec<f32> = decoded
            .iter()
            .zip(&self.samples)
            .map(|(d, r)| d - r)
            .collect();
        let energy = |s: &[f32]| s.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
        let noise = energy(&error);
        let snr_db = if noise == 0.0 {
            PERFECT_SNR_DB
        } else {
            db(energy(&self.samples) / noise).min(PERFECT_SNR_DB)
        };

        // Bins below the level of 0 dB SPL all look alike.
        let floor = FULL_SCALE_POWER * undb(-FULL_SCALE_SPL);
        let audible = FULL_SCALE_POWER * undb(-80.0);
        let (mut lsd, mut lsd_frames) = (0.0, 0u32);
        let (mut ratio, mut ratios) = (0.0, 0u32);
        let (mut disturbed, mut frames) = (0u32, 0u32);
        for c in 0..CHANNELS {
            let got = spectra(decoded, c, &self.window);
            let err = spectra(&error, c, &self.window);
            for (f, reference) in self.spectra[c].iter().enumerate() {
                if reference.iter().sum::<f64>() > audible || got[f].iter().sum::<f64>() > audible {
                    let sum: f64 = reference
                        .iter()
                        .zip(&got[f])
                        .map(|(a, b)| (db(a + floor) - db(b + floor)).powi(2))
                        .sum();
                    lsd += (sum / BINS as f64).sqrt();
                    lsd_frames += 1;
                }
                let mut worst = 0.0f64;
                for (band, mask) in self.bands.iter().zip(&self.masks[c][f]) {
                    let r = err[f][band.clone()].iter().sum::<f64>() / mask;
                    worst = worst.max(r);
                    ratio += r;
                    ratios += 1;
                }
                disturbed += u32::from(worst > 1.0);
                frames += 1;
            }
        }
        let mean_ratio = ratio / f64::from(ratios.max(1));
        Scores {
            snr_db,
            lsd_db: lsd / f64::from(lsd_frames.max(1)),
            nmr_db: if mean_ratio == 0.0 {
                PERFECT_NMR_DB
            } else {
                db(mean_ratio).max(PERFECT_NMR_DB)
            },
            disturbed_pct: 100.0 * f64::from(disturbed) / f64::from(frames.max(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::material::Rng;

    fn tone(hz: f64, amplitude: f64) -> Vec<f32> {
        (0..48_000)
            .flat_map(|i| {
                let v = (amplitude * (2.0 * PI * hz * i as f64 / 48_000.0).sin()) as f32;
                [v, v]
            })
            .collect()
    }

    fn noise(rms: f64) -> Vec<f32> {
        let mut rng = Rng::new(7);
        (0..96_000)
            .map(|_| (rng.uniform() * rms * 3f64.sqrt()) as f32)
            .collect()
    }

    fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(a, b)| a + b).collect()
    }

    #[test]
    fn identical_signals_are_perfect() {
        let signal = add(&tone(1000.0, 0.5), &noise(0.05));
        let s = Reference::new(signal.clone()).score(&signal);
        assert_eq!(s.snr_db, PERFECT_SNR_DB);
        assert_eq!(s.lsd_db, 0.0);
        assert_eq!(s.nmr_db, PERFECT_NMR_DB);
        assert_eq!(s.disturbed_pct, 0.0);
    }

    #[test]
    fn snr_is_the_level_of_the_added_noise() {
        let signal = tone(1000.0, 0.5);
        let reference = Reference::new(signal.clone());
        // The tone's mean square is 0.125.
        for snr in [20.0, 40.0] {
            let s = reference.score(&add(&signal, &noise((0.125 / undb(snr)).sqrt())));
            assert!((s.snr_db - snr).abs() < 0.1, "{snr} -> {}", s.snr_db);
        }
    }

    #[test]
    fn lsd_of_a_gain_change_is_the_gain() {
        let signal = noise(0.1);
        let louder: Vec<f32> = signal.iter().map(|v| v * 2.0).collect();
        let s = Reference::new(signal).score(&louder);
        assert!((s.lsd_db - 6.02).abs() < 0.05, "{}", s.lsd_db);
    }

    #[test]
    fn nmr_follows_the_noise_level_and_lsd_grows_with_it() {
        let signal = tone(1000.0, 0.5);
        let reference = Reference::new(signal.clone());
        let quiet = reference.score(&add(&signal, &noise(0.001)));
        let loud = reference.score(&add(&signal, &noise(0.01)));
        assert!(
            (loud.nmr_db - quiet.nmr_db - 20.0).abs() < 0.2,
            "{} {}",
            quiet.nmr_db,
            loud.nmr_db
        );
        assert!(loud.lsd_db > quiet.lsd_db);
    }

    #[test]
    fn noise_near_the_masker_counts_less_than_noise_far_from_it() {
        let signal = tone(1000.0, 0.5);
        let reference = Reference::new(signal.clone());
        let near = reference.score(&add(&signal, &tone(1100.0, 0.005)));
        let far = reference.score(&add(&signal, &tone(6000.0, 0.005)));
        assert!(far.nmr_db > near.nmr_db + 10.0, "{near:?} {far:?}");
        assert!((far.snr_db - near.snr_db).abs() < 0.1);
    }

    #[test]
    fn noise_below_the_threshold_in_quiet_is_inaudible() {
        let silence = vec![0.0; 96_000];
        let s = Reference::new(silence).score(&noise(1e-7));
        assert!(s.nmr_db < 0.0, "{s:?}");
        assert_eq!(s.disturbed_pct, 0.0);
    }
}
