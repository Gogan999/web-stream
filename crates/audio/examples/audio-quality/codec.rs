//! Encoding with the crate's encoder, and decoding through packet loss.

use std::time::Instant;

use opus::{Application, Channels, Decoder, Signal};
use ws_audio::convert::CHANNELS;
use ws_audio::encode::{MAX_PACKET_BYTES, OpusFrameEncoder};

use crate::Error;
use crate::material::Rng;

/// RFC 2198: one redundant block header and the primary's.
pub const RED_HEADER: usize = 5;
/// The most str0m puts in one RED datagram, and RED's 10-bit block length.
const RED_BUDGET: usize = MAX_PACKET_BYTES;
const RED_BLOCK_MAX: usize = 1023;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Config {
    pub application: Application,
    pub frame_ms: u32,
    pub bitrate: u32,
    pub music: bool,
    pub fec: bool,
    /// The loss the encoder is told to expect, in percent.
    pub expected_loss: i32,
}

impl Config {
    /// What the host runs, at this bitrate and frame length.
    pub fn host(bitrate: u32, frame_ms: u32) -> Self {
        Self {
            application: Application::LowDelay,
            frame_ms,
            bitrate,
            music: false,
            fec: false,
            expected_loss: 0,
        }
    }

    pub fn name(&self) -> String {
        let app = match self.application {
            Application::LowDelay => "lowdelay",
            Application::Audio => "audio",
            Application::Voip => "voip",
        };
        format!(
            "{app} {}ms {}k {}",
            self.frame_ms,
            self.bitrate / 1000,
            if self.music { "music" } else { "auto" }
        )
    }

    pub fn frame_samples(&self) -> usize {
        48 * self.frame_ms as usize
    }
}

pub struct Encoded {
    pub packets: Vec<Vec<u8>>,
    /// Samples per channel the decoded signal lags the input by.
    pub delay: usize,
    frame_samples: usize,
}

impl Encoded {
    pub fn kbps(&self) -> f64 {
        let bytes: usize = self.packets.iter().map(Vec::len).sum();
        let seconds = (self.packets.len() * self.frame_samples) as f64 / 48_000.0;
        bytes as f64 * 8.0 / seconds / 1000.0
    }

    pub fn max_packet(&self) -> usize {
        self.packets.iter().map(Vec::len).max().unwrap_or(0)
    }

    /// Percent of packets in each of Opus's modes: SILK, hybrid, CELT.
    pub fn modes(&self) -> [f64; 3] {
        let mut count = [0.0; 3];
        for p in &self.packets {
            // The mode is the top five bits of the first byte (RFC 6716, 3.1).
            count[match p[0] >> 3 {
                0..=11 => 0,
                12..=15 => 1,
                _ => 2,
            }] += 100.0 / self.packets.len() as f64;
        }
        count
    }

    fn frame_time(&self) -> f64 {
        self.frame_samples as f64 / 48_000.0
    }
}

/// Decodes a sender's packet dump, `[u64 capture_time us][u32 len][Opus packet]` each, to
/// interleaved samples. What Opus DTX left out is silence.
pub fn decode_dump(mut dump: &[u8]) -> Result<Vec<f32>, Error> {
    /// The longest frame Opus has, 120 ms.
    const MAX_FRAME: usize = 5_760;
    /// As in encode.rs: a packet this short stands for silence, and more of it may follow unsent.
    const DTX_PACKET_MAX: usize = 2;
    /// Opus sends a full packet at least every 400 ms.
    const DTX_MAX: u64 = 19_200;
    let mut decoder = Decoder::new(48_000, Channels::Stereo)?;
    let mut frame = vec![0f32; MAX_FRAME * CHANNELS];
    let mut out = vec![];
    // Where a DTX packet ends, in microseconds.
    let mut dtx_until = None;
    while !dump.is_empty() {
        let (head, rest) = dump.split_at_checked(12).ok_or("packet dump cut short")?;
        let at = u64::from_le_bytes(head[..8].try_into()?);
        let len = u32::from_le_bytes(head[8..].try_into()?) as usize;
        let (packet, rest) = rest.split_at_checked(len).ok_or("packet dump cut short")?;
        let samples = decoder.decode_float(packet, &mut frame, false)?;
        if let Some(until) = dtx_until {
            let left_out = (at.saturating_sub(until) * 48 + 500) / 1000;
            if left_out > DTX_MAX {
                return Err(format!("{left_out} samples missing after a DTX packet").into());
            }
            out.resize(out.len() + left_out as usize * CHANNELS, 0.0);
        }
        dtx_until = (len <= DTX_PACKET_MAX).then_some(at + samples as u64 * 1000 / 48);
        out.extend_from_slice(&frame[..samples * CHANNELS]);
        dump = rest;
    }
    Ok(out)
}

pub fn encode(samples: &[f32], config: Config) -> Result<Encoded, Error> {
    let mut encoder = OpusFrameEncoder::with_application(config.bitrate, config.application)?;
    encoder.set_frame_ms(config.frame_ms)?;
    let codec = encoder.codec_mut();
    if config.music {
        codec.set_signal(Signal::Music)?;
    }
    if config.fec {
        codec.set_inband_fec(true)?;
    }
    if config.expected_loss > 0 {
        codec.set_packet_loss_perc(config.expected_loss)?;
    }
    let delay = codec.get_lookahead()? as usize;
    // Silence after the signal so the delayed end of it comes out.
    let frame = config.frame_samples();
    let total = (samples.len() / CHANNELS + delay).div_ceil(frame) * frame;
    let mut input = samples.to_vec();
    input.resize(total * CHANNELS, 0.0);
    let mut packets = vec![];
    encoder.push(&input, Instant::now(), |p| packets.push(p.data.to_vec()))?;
    Ok(Encoded {
        packets,
        delay,
        frame_samples: frame,
    })
}

/// How a lost packet is made up for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Recovery {
    /// The decoder's concealment.
    Plc,
    /// The next packet's in-band FEC, when that packet arrived.
    Fec,
    /// A copy in the next packet, however large that makes it.
    Red,
    /// A copy in the next packet only when both fit in one datagram.
    RedWithinMtu,
}

impl Recovery {
    pub fn name(self) -> &'static str {
        match self {
            Self::Plc => "plc",
            Self::Fec => "fec",
            Self::Red => "red",
            Self::RedWithinMtu => "red-mtu",
        }
    }
}

fn red_fits(previous: usize, current: usize) -> bool {
    previous <= RED_BLOCK_MAX && previous + current + RED_HEADER <= RED_BUDGET
}

/// Bytes per packet that redundancy adds, as kb/s, and the share of packets able to carry it.
pub fn red_cost(encoded: &Encoded, recovery: Recovery) -> (f64, f64) {
    let pairs = encoded.packets.windows(2);
    let n = pairs.len().max(1) as f64;
    let (mut bytes, mut carried) = (0usize, 0usize);
    for pair in pairs {
        if recovery == Recovery::Red || red_fits(pair[0].len(), pair[1].len()) {
            bytes += pair[0].len() + RED_HEADER;
            carried += 1;
        }
    }
    (
        bytes as f64 * 8.0 / (n * encoded.frame_time()) / 1000.0,
        100.0 * carried as f64 / n,
    )
}

/// Decodes `frames` samples per channel, aligned with the input, losing the packets `lost` names.
pub fn decode(
    encoded: &Encoded,
    frames: usize,
    lost: &[bool],
    recovery: Recovery,
) -> Result<Vec<f32>, Error> {
    let mut decoder = Decoder::new(48_000, Channels::Stereo)?;
    let mut frame = vec![0.0f32; encoded.frame_samples * CHANNELS];
    let mut out = Vec::with_capacity(encoded.packets.len() * frame.len());
    let is_lost = |i: usize| lost.get(i).copied().unwrap_or(false);
    for (i, packet) in encoded.packets.iter().enumerate() {
        let next = encoded.packets.get(i + 1).filter(|_| !is_lost(i + 1));
        let (data, fec): (&[u8], bool) = if !is_lost(i) {
            (packet, false)
        } else {
            match (recovery, next) {
                (Recovery::Fec, Some(next)) => (next, true),
                (Recovery::Red, Some(_)) => (packet, false),
                (Recovery::RedWithinMtu, Some(next)) if red_fits(packet.len(), next.len()) => {
                    (packet, false)
                }
                _ => (&[], false),
            }
        };
        let decoded = decoder.decode_float(data, &mut frame, fec)?;
        out.extend_from_slice(&frame[..decoded * CHANNELS]);
    }
    let start = encoded.delay * CHANNELS;
    out.resize(out.len().max(start + frames * CHANNELS), 0.0);
    Ok(out[start..start + frames * CHANNELS].to_vec())
}

/// Which of `n` packets are lost. A burst length above 1 gives a two-state (Gilbert) chain with
/// that mean, at the same overall rate.
pub fn loss_pattern(n: usize, rate: f64, burst: f64, seed: u64) -> Vec<bool> {
    let mut rng = Rng::new(seed);
    let mut lost = false;
    (0..n)
        .map(|_| {
            lost = if burst <= 1.0 {
                rng.unit() < rate
            } else if lost {
                rng.unit() >= 1.0 / burst
            } else {
                rng.unit() < rate / (burst * (1.0 - rate))
            };
            lost
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::material;
    use crate::metrics::Reference;

    #[test]
    fn decoded_audio_is_aligned_with_the_input() {
        let mix = material::generated().remove(4).samples;
        let reference = Reference::new(mix.clone());
        for application in [Application::LowDelay, Application::Audio] {
            let config = Config {
                application,
                ..Config::host(256_000, 10)
            };
            let mut encoded = encode(&mix, config).unwrap();
            let delay = encoded.delay;
            let best = (delay - 8..=delay + 8)
                .map(|shift| {
                    encoded.delay = shift;
                    let out = decode(&encoded, mix.len() / 2, &[], Recovery::Plc).unwrap();
                    (shift, reference.score(&out).snr_db)
                })
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();
            assert_eq!(best.0, delay, "{application:?}: {best:?}");
        }
    }

    #[test]
    fn loss_patterns_have_the_rate_and_burst_length_asked_for() {
        for burst in [1.0, 3.0] {
            let lost = loss_pattern(1_000_000, 0.05, burst, 1);
            let count = lost.iter().filter(|&&l| l).count() as f64;
            let starts = lost.windows(2).filter(|w| !w[0] && w[1]).count() as f64;
            assert!((count / 1e6 - 0.05).abs() < 0.002);
            let expected = if burst > 1.0 { burst } else { 1.0 / 0.95 };
            assert!((count / starts - expected).abs() < 0.1);
        }
    }

    #[test]
    fn redundancy_restores_every_packet_followed_by_one_that_arrived() {
        let tone = material::generated().remove(0).samples;
        let encoded = encode(&tone, Config::host(128_000, 10)).unwrap();
        let mut lost = vec![false; encoded.packets.len()];
        lost[50] = true;
        let frames = tone.len() / 2;
        let clean = decode(&encoded, frames, &[], Recovery::Plc).unwrap();
        let red = decode(&encoded, frames, &lost, Recovery::Red).unwrap();
        let plc = decode(&encoded, frames, &lost, Recovery::Plc).unwrap();
        assert_eq!(clean, red);
        assert!(clean != plc);
    }
}
