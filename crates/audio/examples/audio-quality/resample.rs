//! The crate's fallback resampler against an ideal one, a sine at a time.

use std::f64::consts::TAU;

use ws_audio::convert::{Converter, InputFormat, SampleFormat};

const AMPLITUDE: f64 = 0.5;

pub struct Point {
    pub rate: u32,
    pub hz: f64,
    /// Gain at the input frequency; `None` above 24 kHz, where an ideal resampler outputs nothing.
    pub gain_db: Option<f64>,
    /// Everything that is not at the input frequency (all of the output above 24 kHz), relative to
    /// the input.
    pub alias_db: f64,
    /// Error against the ideal output, relative to the input.
    pub error_db: f64,
}

pub fn measure(rate: u32, hz: f64) -> Point {
    let input: Vec<u8> = (0..rate)
        .flat_map(|i| {
            let v = (AMPLITUDE * (TAU * hz * f64::from(i) / f64::from(rate)).sin()) as f32;
            let [a, b, c, d] = v.to_le_bytes();
            [a, b, c, d, a, b, c, d]
        })
        .collect();
    let mut out = vec![];
    let mut converter = Converter::new(InputFormat {
        format: SampleFormat::F32,
        channels: 2,
        rate,
    });
    converter.push(&input, &mut out);
    let left: Vec<f64> = out.iter().step_by(2).map(|&v| f64::from(v)).collect();
    // The converter is late by its filter's delay, and starts from silence, which takes twice that
    // to leave the filter.
    let delay = converter.delay().as_secs_f64();
    let time = |m: usize| m as f64 / 48_000.0 - delay;
    let skip = (2.0 * delay * 48_000.0).ceil() as usize + 16;
    let body = &left[skip..];
    let power =
        |v: &mut dyn Iterator<Item = f64>| v.map(|v| v * v).sum::<f64>() / body.len() as f64;
    let reference = AMPLITUDE * AMPLITUDE / 2.0;
    let level = |p: f64| 10.0 * (p / reference).max(1e-20).log10();
    let audible = hz < 24_000.0;
    let ideal = |m: usize| {
        if audible {
            AMPLITUDE * (TAU * hz * time(m)).sin()
        } else {
            0.0
        }
    };
    let error_db = level(power(
        &mut body.iter().enumerate().map(|(i, v)| v - ideal(i + skip)),
    ));

    if !audible {
        let alias_db = level(power(&mut body.iter().copied()));
        return Point {
            rate,
            hz,
            gain_db: None,
            alias_db,
            error_db,
        };
    }
    // Least-squares fit of a sine and cosine at the input frequency.
    let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (i, &y) in body.iter().enumerate() {
        let (s, c) = (TAU * hz * time(i + skip)).sin_cos();
        ss += s * s;
        cc += c * c;
        sc += s * c;
        ys += y * s;
        yc += y * c;
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((ys * cc - yc * sc) / det, (yc * ss - ys * sc) / det);
    let residual = power(&mut body.iter().enumerate().map(|(i, v)| {
        let (s, c) = (TAU * hz * time(i + skip)).sin_cos();
        v - a * s - b * c
    }));
    Point {
        rate,
        hz,
        gain_db: Some(level((a * a + b * b) / 2.0)),
        alias_db: level(residual),
        error_db,
    }
}

pub fn all() -> Vec<Point> {
    const PASS: [f64; 7] = [
        100.0, 1_000.0, 5_000.0, 10_000.0, 15_000.0, 18_000.0, 20_000.0,
    ];
    const STOP: [f64; 4] = [25_000.0, 30_000.0, 36_000.0, 44_000.0];
    PASS.iter()
        .map(|&hz| measure(44_100, hz))
        .chain(PASS.iter().chain(&STOP).map(|&hz| measure(96_000, hz)))
        .collect()
}
