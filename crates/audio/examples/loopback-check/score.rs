//! The test signal, and what is wrong with a recording of it.
//!
//! The signal is a function of the sample number, so a recording can be compared sample by sample
//! and a lost or extra sample shows as a change in the number that fits.

use std::f64::consts::TAU;

const RATE: f64 = 48_000.0;
/// Hz and share of the level. No common period, so a shift by a whole number of 10 ms buffers does
/// not look like no shift.
const TONES: [(f64, f64); 3] = [(331.7, 0.5), (1013.3, 0.3), (2741.9, 0.2)];
const WINDOW: usize = 480;
/// The largest number of lost or extra samples that is recognised.
const REACH: usize = 14_400;
/// Skipped after the onset before lining up, so a fault right at the start does not spoil it.
const SETTLE: usize = 9_600;
/// How far from the onset the signal's first sample is looked for.
const NEAR_ONSET: usize = 4_800;
/// Zeros in a row that count as silence and not as the signal crossing zero.
const ZERO_RUN: usize = 24;

/// Sample number `at` of the signal, which never exceeds `level`.
pub fn signal(at: f64, level: f64) -> f64 {
    let sum: f64 = TONES
        .iter()
        .map(|(hz, share)| share * (TAU * (hz * at / RATE).fract()).sin())
        .sum();
    sum * level
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fault {
    pub start: usize,
    pub end: usize,
    /// Samples lost (positive) or added (negative).
    pub shift: i64,
    /// The longest run of silence inside.
    pub zeros: usize,
    pub error: f64,
}

impl Fault {
    pub fn kind(&self) -> &'static str {
        match (self.shift, self.zeros >= ZERO_RUN) {
            (s, true) if s < 0 => "zeros inserted",
            (_, true) => "sound replaced by zeros",
            (0, _) => "click",
            (s, _) if s > 0 => "samples missing",
            _ => "samples repeated",
        }
    }
}

#[derive(Debug)]
pub struct Score {
    /// Recorded level over the level played.
    pub gain: f64,
    pub scored: usize,
    /// Signal number minus recording index, from the last fault on.
    pub offset: f64,
    /// Median over 10 ms windows of the largest error, and the error that counts as a fault.
    pub noise: f64,
    pub threshold: f64,
    pub faults: Vec<Fault>,
}

struct Fit<'a> {
    x: &'a [f32],
    level: f64,
    gain: f64,
}

impl Fit<'_> {
    fn error(&self, i: usize, offset: f64) -> f64 {
        (f64::from(self.x[i]) - self.gain * signal(i as f64 + offset, self.level)).abs()
    }

    fn worst(&self, from: usize, offset: f64) -> f64 {
        (from..from + WINDOW)
            .map(|i| self.error(i, offset))
            .fold(0.0, f64::max)
    }

    /// The smallest change to `offset` that makes the window at `from` fit.
    fn shift(&self, from: usize, offset: f64, threshold: f64) -> Option<i64> {
        let first = from as f64 + offset - REACH as f64;
        let table: Vec<f64> = (0..2 * REACH + WINDOW)
            .map(|k| self.gain * signal(first + k as f64, self.level))
            .collect();
        let fits = |shift: i64| {
            let at = (REACH as i64 + shift) as usize;
            let window = &self.x[from..from + WINDOW];
            window
                .iter()
                .zip(&table[at..])
                .all(|(x, s)| (f64::from(*x) - s).abs() <= threshold)
        };
        (0..REACH as i64)
            .flat_map(|d| [d, -d])
            .find(|&shift| fits(shift))
    }
}

/// Correlation of the window at `from` with the signal, and the gain between them.
fn correlate(x: &[f32], from: usize, offset: f64, level: f64) -> (f64, f64) {
    let (mut xs, mut xx, mut ss) = (0.0, 0.0, 0.0);
    for (i, x) in x[from..from + 4 * WINDOW].iter().enumerate() {
        let s = signal((from + i) as f64 + offset, level);
        let x = f64::from(*x);
        xs += x * s;
        xx += x * x;
        ss += s * s;
    }
    (xs / (xx * ss).sqrt().max(1e-12), xs / ss)
}

fn line_up(x: &[f32], onset: usize, level: f64) -> Result<(f64, f64), String> {
    let from = onset + SETTLE;
    let quality = |offset: f64| correlate(x, from, offset, level).0;
    // The signal is computed once for the whole search: its sines are what takes the time.
    let first = (SETTLE - NEAR_ONSET) as f64;
    let table: Vec<f64> = (0..2 * NEAR_ONSET + 4 * WINDOW)
        .map(|k| signal(first + k as f64, level))
        .collect();
    let window = &x[from..from + 4 * WINDOW];
    let mut best = (-1.0, 0.0);
    for (d, s) in table.windows(window.len()).enumerate() {
        let (mut xs, mut ss) = (0.0, 0.0);
        for (x, s) in window.iter().zip(s) {
            xs += f64::from(*x) * s;
            ss += s * s;
        }
        let q = xs / ss.sqrt();
        if q > best.0 {
            best = (q, d as f64 - NEAR_ONSET as f64 - onset as f64);
        }
    }
    // A resampled recording sits between two samples.
    let (mut low, mut high) = (best.1 - 1.0, best.1 + 1.0);
    for _ in 0..40 {
        let third = (high - low) / 3.0;
        if quality(low + third) < quality(high - third) {
            low += third;
        } else {
            high -= third;
        }
    }
    let mut offset = (low + high) / 2.0;
    if (offset - offset.round()).abs() < 0.01 {
        offset = offset.round();
    }
    let (q, gain) = correlate(x, from, offset, level);
    if q < 0.99 {
        return Err(format!(
            "the signal was not recognised (correlation {q:.3})"
        ));
    }
    Ok((offset, gain))
}

fn longest_silence(x: &[f32], quiet: f64) -> usize {
    let (mut run, mut longest) = (0, 0);
    for v in x {
        run = if f64::from(v.abs()) < quiet {
            run + 1
        } else {
            0
        };
        longest = longest.max(run);
    }
    longest
}

/// Compares one channel of a recording with the first `played` samples of the signal.
pub fn score(x: &[f32], level: f64, played: usize) -> Result<Score, String> {
    let onset = x
        .iter()
        .position(|v| f64::from(v.abs()) > level * 0.02)
        .ok_or("nothing but silence was recorded")?;
    if x.len() < onset + SETTLE + 8 * WINDOW {
        return Err("the recording is too short".into());
    }
    let (mut offset, gain) = line_up(x, onset, level)?;
    let fit = Fit { x, level, gain };
    // The last samples are left out: the codec's delay cuts them off.
    let end_at = |offset: f64| {
        let last = (played as f64 - offset) as usize;
        last.saturating_sub(4 * WINDOW).min(x.len())
    };

    // The first 10 ms are the codec starting up, not a fault.
    let first = onset + WINDOW;
    let mut errors: Vec<f64> = (first..end_at(offset).saturating_sub(WINDOW))
        .step_by(WINDOW)
        .take(200)
        .map(|i| fit.worst(i, offset))
        .collect();
    errors.sort_by(f64::total_cmp);
    let noise = errors.get(errors.len() / 2).copied().unwrap_or(0.0);
    let threshold = (noise * 6.0).max(level * 4e-4);

    // It was lined up behind the start, and samples may have been lost in between.
    if first + WINDOW <= x.len() {
        offset += fit.shift(first, offset, threshold).unwrap_or(0) as f64;
    }

    let mut faults = vec![];
    let mut i = first;
    while i + WINDOW <= end_at(offset) {
        let Some(start) = (i..i + WINDOW).find(|&k| fit.error(k, offset) > threshold) else {
            i += WINDOW;
            continue;
        };
        let mut resume = start + 1;
        let shift = loop {
            if resume + WINDOW > x.len() {
                break None;
            }
            if let Some(shift) = fit.shift(resume, offset, threshold) {
                break Some(shift);
            }
            resume += WINDOW / 2;
        };
        let after = offset + shift.unwrap_or(0) as f64;
        let mut end = resume.min(x.len());
        while shift.is_some() && end > start + 1 && fit.error(end - 1, after) <= threshold {
            end -= 1;
        }
        faults.push(Fault {
            start,
            end,
            shift: shift.unwrap_or(0),
            zeros: longest_silence(&x[start.saturating_sub(8)..end], level * 0.01),
            error: (start..end)
                .map(|k| fit.error(k, offset))
                .fold(0.0, f64::max),
        });
        if shift.is_none() {
            break;
        }
        offset = after;
        i = resume + WINDOW;
    }
    Ok(Score {
        gain,
        offset,
        scored: end_at(offset).saturating_sub(first),
        noise,
        threshold,
        faults,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use ws_audio::encode::OpusFrameEncoder;

    const LEVEL: f64 = 0.5;
    const LEAD: usize = 1_234;
    const PLAYED: usize = 96_000;
    const FAULT: usize = 50_000;

    fn recording() -> Vec<f32> {
        let mut x = vec![0.0; LEAD];
        x.extend((0..PLAYED).map(|i| signal(i as f64, LEVEL) as f32));
        x.resize(x.len() + 4_800, 0.0);
        x
    }

    /// The recording after the host's encoder and a decoder, which is how the example hears it.
    fn through_opus(x: &[f32]) -> Vec<f32> {
        let stereo: Vec<f32> = x.iter().flat_map(|v| [*v, *v]).collect();
        let mut encoder = OpusFrameEncoder::new(510_000).unwrap();
        let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut out = vec![];
        let mut frame = vec![0f32; WINDOW * 2];
        encoder
            .push(&stereo, Instant::now(), |p| {
                decoder.decode_float(&p.data, &mut frame, false).unwrap();
                out.extend(frame.iter().step_by(2));
            })
            .unwrap();
        out
    }

    fn only_fault(x: &[f32]) -> Fault {
        let s = score(x, LEVEL, PLAYED).unwrap();
        assert_eq!(s.faults.len(), 1, "{s:?}");
        assert!(s.faults[0].start.abs_diff(FAULT) < 600, "{s:?}");
        s.faults[0].clone()
    }

    #[test]
    fn a_clean_recording_has_no_faults() {
        for x in [recording(), through_opus(&recording())] {
            let s = score(&x, LEVEL, PLAYED).unwrap();
            assert!(s.faults.is_empty(), "{s:?}");
            assert!((s.gain - 1.0).abs() < 0.01, "{s:?}");
        }
    }

    #[test]
    fn lost_and_repeated_samples_are_counted() {
        for n in [1, 48, 480, 960] {
            let mut lost = recording();
            lost.drain(FAULT..FAULT + n);
            let mut repeated = recording();
            let again = repeated[FAULT - n..FAULT].to_vec();
            repeated.splice(FAULT..FAULT, again);
            for (x, shift, kind) in [
                (&lost, n as i64, "samples missing"),
                (&repeated, -(n as i64), "samples repeated"),
            ] {
                for x in [x.clone(), through_opus(x)] {
                    let f = only_fault(&x);
                    assert_eq!((f.shift, f.kind()), (shift, kind), "{f:?}");
                }
            }
        }
    }

    #[test]
    fn a_loss_right_after_the_start_is_one_fault() {
        let mut x = recording();
        let at = LEAD + 1_056;
        x.drain(at..at + 384);
        for x in [x.clone(), through_opus(&x)] {
            let s = score(&x, LEVEL, PLAYED).unwrap();
            assert_eq!(s.faults.len(), 1, "{s:?}");
            assert_eq!(s.faults[0].shift, 384, "{s:?}");
            assert!(s.faults[0].start.abs_diff(at) < 200, "{s:?}");
        }
    }

    #[test]
    fn zeros_are_told_apart_from_other_faults() {
        let mut inserted = recording();
        inserted.splice(FAULT..FAULT, vec![0.0; 960]);
        let mut replaced = recording();
        replaced[FAULT..FAULT + 480].fill(0.0);
        for (x, shift, kind) in [
            (inserted, -960, "zeros inserted"),
            (replaced, 0, "sound replaced by zeros"),
        ] {
            for x in [x.clone(), through_opus(&x)] {
                let f = only_fault(&x);
                assert_eq!((f.shift, f.kind()), (shift, kind), "{f:?}");
            }
        }
    }

    #[test]
    fn a_single_wrong_sample_is_a_click() {
        let mut x = recording();
        x[FAULT] += 0.2;
        for x in [x.clone(), through_opus(&x)] {
            let f = only_fault(&x);
            assert_eq!((f.shift, f.kind()), (0, "click"), "{f:?}");
        }
    }
}
