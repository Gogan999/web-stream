//! Scores what a browser decoded (`web/test/lib/audio.js`) against what was sent.
//!
//! The browser's jitter buffer (NetEQ) stretches and shrinks time to hold its delay, so one offset
//! does not line the whole recording up: it is found again for every half second, around the one
//! before. A stretch inside a block still counts against that block.

use std::path::Path;

use crate::codec::{self, Config, Recovery};
use crate::material::{self, Rng};
use crate::metrics::{Reference, Scores};
use crate::{Error, SCORE_HEADER, columns};

const TAIL: usize = 48_000;
const BLOCK: usize = 24_000;
/// The excerpt of a block its offset is found with.
const PROBE: usize = 4_800;
const SEARCH: isize = 1_500;
/// Searched when nothing near the last offset matches well.
const WIDE_SEARCH: isize = 24_000;
/// An audible gap: 10 ms windows this far under the level sent, where something was to be heard.
const GAP_WINDOW: usize = 480;

/// The shape of a signal: what goes out before the material, at a setting every receiver plays
/// (silence, soft noise for the jitter buffer to settle on, the marker to line up by, silence), and
/// how much of each item follows.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub lead_ms: usize,
    pub item_ms: usize,
}

impl Layout {
    fn marker(self) -> std::ops::Range<usize> {
        (self.lead_ms - 1_000) * 48..(self.lead_ms - 800) * 48
    }

    fn lead(self) -> Vec<f32> {
        let mut rng = Rng::new(11);
        let marker = self.marker();
        (0..self.lead_ms * 48)
            .flat_map(|i| {
                let level = if marker.contains(&i) {
                    0.4
                } else if (500 * 48..marker.start).contains(&i) {
                    0.02
                } else {
                    0.0
                };
                let v = (rng.uniform() * level) as f32;
                [v, v]
            })
            .collect()
    }

    fn items(self) -> Vec<material::Item> {
        let mut items = material::generated();
        for item in &mut items {
            item.samples.truncate(self.item_ms * 48 * 2);
        }
        items
    }
}

fn read(path: &Path) -> Result<Vec<f32>, Error> {
    Ok(std::fs::read(path)?
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect())
}

/// Writes the signal to send: the lead, the generated items, a second of silence.
pub fn write_signal(path: &Path, layout: Layout) -> Result<(), Error> {
    let mut signal = layout.lead();
    for item in layout.items() {
        signal.extend(item.samples);
    }
    signal.resize(signal.len() + TAIL * 2, 0.0);
    let bytes: Vec<u8> = signal.iter().flat_map(|v| v.to_le_bytes()).collect();
    std::fs::write(path, bytes)?;
    Ok(())
}

fn mono(interleaved: &[f32]) -> Vec<f64> {
    interleaved
        .chunks_exact(2)
        .map(|f| f64::from(f[0]) + f64::from(f[1]))
        .collect()
}

/// The offset in `range` at which `probe` (which starts at `at` in the reference) best matches
/// `got`, and the normalized correlation there.
fn best_offset(
    probe: &[f64],
    got: &[f64],
    at: usize,
    range: std::ops::RangeInclusive<isize>,
) -> (isize, f64) {
    let power: f64 = probe.iter().map(|v| v * v).sum();
    let mut best = (*range.start(), 0.0);
    for offset in range {
        let Some(start) = at.checked_add_signed(offset) else {
            continue;
        };
        let Some(there) = got.get(start..start + probe.len()) else {
            break;
        };
        let (mut dot, mut energy) = (0.0, 0.0);
        for (a, b) in probe.iter().zip(there) {
            dot += a * b;
            energy += b * b;
        }
        let c = dot / (power * energy).sqrt().max(1e-12);
        if c > best.1 {
            best = (offset, c);
        }
    }
    best
}

fn block_scores(reference: &[f32], got: &[f32], into: &mut Vec<Scores>) {
    for (r, g) in reference.chunks(BLOCK * 2).zip(got.chunks(BLOCK * 2)) {
        into.push(Reference::new(r.to_vec()).score(g));
    }
}

/// Each metric's median on its own, which a few disturbed blocks cannot move far.
fn median(all: &[Scores]) -> Scores {
    let of = |f: fn(&Scores) -> f64| {
        let mut v: Vec<f64> = all.iter().map(f).collect();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    Scores {
        snr_db: of(|s| s.snr_db),
        lsd_db: of(|s| s.lsd_db),
        nmr_db: of(|s| s.nmr_db),
        disturbed_pct: of(|s| s.disturbed_pct),
    }
}

/// Runs of audible gap in `got` against `reference`, and their total length in windows.
fn gaps(reference: &[f32], got: &[f32]) -> (u32, u32) {
    let power = |w: &[f32]| w.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / w.len() as f64;
    let (mut runs, mut windows, mut inside) = (0, 0, false);
    for (r, g) in reference
        .chunks(GAP_WINDOW * 2)
        .zip(got.chunks(GAP_WINDOW * 2))
    {
        // -50 dBFS, and 15 dB under what was sent.
        let gap = power(r) > 1e-5 && power(g) < power(r) * 0.0316;
        runs += u32::from(gap && !inside);
        windows += u32::from(gap);
        inside = gap;
    }
    (runs, windows)
}

pub fn score(recording: &Path, kbps: u32, frame_ms: u32, layout: Layout) -> Result<(), Error> {
    let got = read(recording)?;
    let got_mono = mono(&got);
    let lead_mono = mono(&layout.lead());
    let marker = layout.marker();
    let (mut offset, marker_match) = best_offset(
        &lead_mono[marker.clone()],
        &got_mono,
        marker.start,
        -(marker.start as isize)..=got_mono.len() as isize,
    );

    let items = layout.items();
    let mut at = layout.lead_ms * 48;
    let (mut gap_runs, mut gap_windows) = (0, 0);
    let (mut moves, mut unmatched, mut blocks) = (0, 0, 0);
    let mut through_browser = vec![];
    let mut browser_blocks = vec![];
    for item in &items {
        let reference_mono = mono(&item.samples);
        let mut aligned = vec![0.0f32; item.samples.len()];
        for block in (0..reference_mono.len()).step_by(BLOCK) {
            let end = (block + BLOCK).min(reference_mono.len());
            // The loudest excerpt says most about where the block went.
            let energy =
                |s: usize| -> f64 { reference_mono[s..s + PROBE].iter().map(|v| v * v).sum() };
            let probe = (block..=end - PROBE)
                .step_by(PROBE / 4)
                .max_by(|&a, &b| energy(a).total_cmp(&energy(b)))
                .unwrap_or(block);
            let search = |width: isize| {
                best_offset(
                    &reference_mono[probe..probe + PROBE],
                    &got_mono,
                    at + probe,
                    offset - width..=offset + width,
                )
            };
            let (mut found, mut c) = search(SEARCH);
            if c < 0.8 {
                let wide = search(WIDE_SEARCH);
                if wide.1 > c + 0.1 {
                    (found, c) = wide;
                }
            }
            blocks += 1;
            if c > 0.3 {
                moves += u32::from(found != offset);
                offset = found;
            } else {
                unmatched += 1;
            }
            let from = (at + block).saturating_add_signed(offset) * 2;
            for (i, v) in aligned[block * 2..end * 2].iter_mut().enumerate() {
                *v = got.get(from + i).copied().unwrap_or(0.0);
            }
        }
        through_browser.push(Reference::new(item.samples.clone()).score(&aligned));
        block_scores(&item.samples, &aligned, &mut browser_blocks);
        let (runs, windows) = gaps(&item.samples, &aligned);
        gap_runs += runs;
        gap_windows += windows;
        at += reference_mono.len();
    }

    // The same encoder's packets, whole and in order, through libopus alone. The second copy is
    // rounded and clipped to 16 bits, which is what Chrome's jitter buffer decodes to.
    let config = Config::host(kbps * 1000, frame_ms);
    let (mut float_blocks, mut pcm16_blocks) = (vec![], vec![]);
    for item in &items {
        let encoded = codec::encode(&item.samples, config)?;
        let out = codec::decode(&encoded, item.samples.len() / 2, &[], Recovery::Plc)?;
        block_scores(&item.samples, &out, &mut float_blocks);
        let pcm16: Vec<f32> = out
            .iter()
            .map(|v| (v * 32768.0).round().clamp(-32768.0, 32767.0) / 32768.0)
            .collect();
        block_scores(&item.samples, &pcm16, &mut pcm16_blocks);
    }

    println!("marker match {marker_match:.3}");
    println!("blocks {blocks}, offset moved in {moves}, no match in {unmatched}");
    let disturbed = browser_blocks
        .iter()
        .zip(&pcm16_blocks)
        .filter(|(b, p)| b.snr_db < p.snr_db - 3.0)
        .count();
    println!("blocks more than 3 dB of SNR behind libopus at 16 bits: {disturbed}");
    println!("median over each item's half-second blocks:");
    println!(
        "{:<12} {SCORE_HEADER}  | libopus, 16-bit{:14}| libopus, float",
        "item", ""
    );
    let per_item = browser_blocks.len() / items.len();
    let row = |name: &str, range: std::ops::Range<usize>| {
        println!(
            "{name:<12} {}  | {}  | {}",
            columns(&median(&browser_blocks[range.clone()])),
            columns(&median(&pcm16_blocks[range.clone()])),
            columns(&median(&float_blocks[range]))
        );
    };
    for (i, item) in items.iter().enumerate() {
        row(&item.name, i * per_item..(i + 1) * per_item);
    }
    row("all blocks", 0..browser_blocks.len());
    println!(
        "{:<12} {}  (mean of whole items, disturbances and all)",
        "mean",
        columns(&Scores::mean(&through_browser))
    );
    let all = Scores::mean(&browser_blocks);
    println!(
        "RESULT {{\"nmr_db\":{:.3},\"snr_db\":{:.3},\"median_nmr_db\":{:.3},\"gaps\":{gap_runs},\"gap_ms\":{}}}",
        all.nmr_db,
        all.snr_db,
        median(&browser_blocks).nmr_db,
        gap_windows * 10
    );
    Ok(())
}
