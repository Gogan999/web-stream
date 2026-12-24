//! Slices 48 kHz stereo into 10 ms (or 20 ms) frames and encodes each one with Opus.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use opus::{Application, Bitrate, Channels, Encoder};
use ws_proto::{AudioDirection, AudioPacket, MicrosMono};

use crate::AudioError;
use crate::convert::{CHANNELS, SAMPLE_RATE};

/// Samples per channel in one 10 ms frame at 48 kHz.
pub const FRAME_SAMPLES: usize = 480;
pub const FRAME_DURATION: Duration = Duration::from_millis(10);
pub const DEFAULT_BITRATE: u32 = 192_000;
/// The transport's datagram size target (str0m's default MTU) and what it takes out of that before
/// splitting a payload: the SRTP tag, then rounding down to the cipher block. RTP headers and
/// extensions are not part of the sum; str0m adds them on top.
pub const DATAGRAM_MTU: usize = 1150;
const SRTP_TAG: usize = 16;
const SRTP_BLOCK: usize = 16;
/// The largest packet the transport sends as one. It cuts a longer one into several RTP packets,
/// which a browser cannot put back together: Opus has no fragmentation.
pub const MAX_PACKET_BYTES: usize = (DATAGRAM_MTU - SRTP_TAG) / SRTP_BLOCK * SRTP_BLOCK;
/// The largest frame while each packet also carries the one before it (RFC 2198 RED): two of them
/// and RED's 5 header bytes fit [`MAX_PACKET_BYTES`]. The transport sends a larger one only once.
pub const MAX_REDUNDANT_FRAME_BYTES: usize = (MAX_PACKET_BYTES - 5) / 2;
/// Frame lengths the encoder accepts, in milliseconds.
pub const FRAME_MS: [u32; 2] = [10, 20];
/// Packet timestamps follow the sample count; they jump forward to the wall clock only when it gets
/// this far ahead at once, never back.
const RESYNC_MICROS: u64 = 80_000;
/// A sound card slower than the PC's clock also leaves the wall clock ahead, a little more with every
/// packet. That is no gap: the receiver plays at its own pace anyway, a jump would be heard, and
/// silence sent to make up for it would only wait in the receiver's buffer. So it stays, for good. One
/// microsecond in this many counts as that, 2000 ppm; cards are within about 100.
const DRIFT_ONE_IN: u64 = 500;
/// Less than this is not taken for drift: silence is made up in whole frames, to the nearest. So what
/// a slow card loses between two pauses, if less, is still made up in the pause, a frame at a time.
const DRIFT_FROM_MICROS: u64 = 5_000;

/// Converts an [`Instant`] to [`MicrosMono`], on the same clock as video frames
/// ([`ws_proto::mono_micros`]).
pub fn micros_mono(at: Instant) -> MicrosMono {
    ws_proto::mono_micros(at)
}

pub struct OpusFrameEncoder {
    encoder: Encoder,
    /// Samples per channel in a frame, and what it becomes after the frame being filled now.
    frame_samples: usize,
    next_frame_samples: usize,
    pending: Vec<f32>,
    pending_start: Option<Instant>,
    next_sequence: u64,
    /// Capture time of the first sample of the next packet, when known.
    next_capture: Option<MicrosMono>,
    /// How much of the wall clock's lead over `next_capture` built up slowly, in microseconds. It never
    /// falls: if the lead does, more was sent than time went by, and the next silence is to be shorter.
    /// Packets read late add a little to it over many pauses, which has the effect of a slower card.
    drift: u64,
    /// Set while packets go out twice; see [`Self::follow_redundancy`].
    redundant: Arc<AtomicBool>,
    /// libopus fits every frame into the buffer it is given, so this caps the bitrate (at about
    /// 448 kb/s for 20 ms frames).
    packet: [u8; MAX_PACKET_BYTES],
}

impl OpusFrameEncoder {
    pub fn new(bitrate: u32) -> Result<Self, AudioError> {
        Self::with_application(bitrate, Application::LowDelay)
    }

    /// Like [`Self::new`] with another Opus application, for `examples/audio-quality`.
    pub fn with_application(bitrate: u32, application: Application) -> Result<Self, AudioError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Stereo, application)?;
        encoder.set_bitrate(Bitrate::Bits(bitrate as i32))?;
        encoder.set_vbr(true)?;
        encoder.set_complexity(10)?;
        Ok(Self {
            encoder,
            frame_samples: FRAME_SAMPLES,
            next_frame_samples: FRAME_SAMPLES,
            pending: Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 4),
            pending_start: None,
            next_sequence: 0,
            next_capture: None,
            drift: 0,
            redundant: Arc::default(),
            packet: [0; MAX_PACKET_BYTES],
        })
    }

    /// The codec itself, for `examples/audio-quality` to read its delay and try settings the host
    /// leaves at their defaults.
    pub fn codec_mut(&mut self) -> &mut Encoder {
        &mut self.encoder
    }

    /// Keeps frames within [`MAX_REDUNDANT_FRAME_BYTES`] whenever `redundant` is set, which
    /// lowers the bitrate if it was above about 220 kb/s with 20 ms frames (440 with 10 ms).
    pub fn follow_redundancy(&mut self, redundant: Arc<AtomicBool>) {
        self.redundant = redundant;
    }

    /// Changes the frame length (one of [`FRAME_MS`]) from the next frame on.
    pub fn set_frame_ms(&mut self, ms: u32) -> Result<(), AudioError> {
        if !FRAME_MS.contains(&ms) {
            return Err(AudioError::Platform(format!(
                "unsupported Opus frame {ms} ms"
            )));
        }
        self.next_frame_samples = SAMPLE_RATE as usize / 1000 * ms as usize;
        if self.pending.is_empty() {
            self.frame_samples = self.next_frame_samples;
        }
        Ok(())
    }

    /// Where a packet starting at wall-clock `wall` sits on the sample clock: right after the
    /// previous packet, unless sound went missing before it.
    fn stamp(&mut self, wall: MicrosMono, samples: usize) -> MicrosMono {
        let length = samples as u64 * 1_000_000 / u64::from(SAMPLE_RATE);
        let at = match self.next_capture {
            Some(t) => {
                let ahead = wall.saturating_sub(t);
                if ahead > self.drift + RESYNC_MICROS {
                    // Over what is missing, and no further.
                    wall - self.drift
                } else {
                    let slow = ahead
                        .saturating_sub(DRIFT_FROM_MICROS)
                        .min(self.drift + length / DRIFT_ONE_IN);
                    self.drift = self.drift.max(slow);
                    t
                }
            }
            None => wall,
        };
        self.next_capture = Some(at + length);
        at
    }

    /// How far the wall clock got ahead of [`Self::clock_end`] slowly, without sound going missing.
    pub fn drift(&self) -> u64 {
        self.drift
    }

    /// For made up silence, which goes out late by design and says nothing about the card.
    pub fn set_drift(&mut self, micros: u64) {
        self.drift = micros;
    }

    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), AudioError> {
        Ok(self.encoder.set_bitrate(Bitrate::Bits(bitrate as i32))?)
    }

    /// Adds interleaved stereo samples whose first frame was captured at `captured_at`, and calls
    /// `emit` for every complete packet.
    pub fn push(
        &mut self,
        samples: &[f32],
        captured_at: Instant,
        mut emit: impl FnMut(AudioPacket),
    ) -> Result<(), AudioError> {
        let samples = &samples[..samples.len() - samples.len() % CHANNELS];
        let mut at = 0;
        while at < samples.len() {
            let frame_len = self.frame_samples * CHANNELS;
            if self.pending.is_empty() {
                let offset = Duration::from_secs_f64((at / CHANNELS) as f64 / 48_000.0);
                self.pending_start = Some(captured_at + offset);
            }
            let take = (frame_len - self.pending.len()).min(samples.len() - at);
            self.pending.extend_from_slice(&samples[at..at + take]);
            at += take;
            if self.pending.len() == frame_len {
                let room = if self.redundant.load(Ordering::Relaxed) {
                    MAX_REDUNDANT_FRAME_BYTES
                } else {
                    MAX_PACKET_BYTES
                };
                let len = self
                    .encoder
                    .encode_float(&self.pending, &mut self.packet[..room])?;
                let wall = micros_mono(self.pending_start.take().unwrap_or(captured_at));
                let capture_time = self.stamp(wall, self.frame_samples);
                emit(AudioPacket {
                    direction: AudioDirection::Playback,
                    sequence: self.next_sequence,
                    capture_time,
                    sample_rate: SAMPLE_RATE,
                    channels: CHANNELS as u8,
                    data: Bytes::copy_from_slice(&self.packet[..len]),
                });
                self.next_sequence += 1;
                self.pending.clear();
                self.frame_samples = self.next_frame_samples;
            }
        }
        Ok(())
    }

    /// Samples waiting for a full frame, per channel.
    pub fn pending_samples(&self) -> usize {
        self.pending.len() / CHANNELS
    }

    /// The capture time of the next sample to be pushed, going by the samples so far. `None` before
    /// the first packet.
    pub fn clock_end(&self) -> Option<MicrosMono> {
        let pending = self.pending_samples() as u64 * 1_000_000 / u64::from(SAMPLE_RATE);
        self.next_capture.map(|t| t + pending)
    }

    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_one_packet_per_10ms_with_running_timestamps() {
        let mut enc = OpusFrameEncoder::new(DEFAULT_BITRATE).unwrap();
        let _ = micros_mono(Instant::now());
        let start = Instant::now();
        let mut frames = vec![];
        // 25 ms arriving as 7 ms + 18 ms chunks.
        let chunk = |n: usize| vec![0.1f32; n * CHANNELS];
        enc.push(&chunk(336), start, |f| frames.push(f)).unwrap();
        assert!(frames.is_empty());
        enc.push(&chunk(864), start + Duration::from_millis(7), |f| {
            frames.push(f)
        })
        .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(enc.pending_samples(), 240);
        assert_eq!(frames[0].sequence, 0);
        assert_eq!(frames[1].sequence, 1);
        assert_eq!(frames[0].capture_time, micros_mono(start));
        let gap = frames[1].capture_time - frames[0].capture_time;
        assert!((9_999..=10_001).contains(&gap), "{gap} us");
        assert!(
            frames
                .iter()
                .all(|f| !f.data.is_empty() && f.data.len() < 1275)
        );
    }

    #[test]
    fn packets_decode_back_to_a_frame_of_audio() {
        let mut enc = OpusFrameEncoder::new(DEFAULT_BITRATE).unwrap();
        let tone: Vec<f32> = (0..FRAME_SAMPLES * 4)
            .flat_map(|i| {
                let v = 0.5 * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin();
                [v, v]
            })
            .collect();
        let mut packets = vec![];
        enc.push(&tone, Instant::now(), |f| packets.push(f.data))
            .unwrap();
        assert!(packets.iter().all(|p| p.len() < 1275));
        assert_eq!(packets.len(), 4);
        let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut out = vec![0f32; FRAME_SAMPLES * CHANNELS];
        let mut energy = 0.0;
        for p in &packets {
            assert_eq!(dec.decode_float(p, &mut out, false).unwrap(), FRAME_SAMPLES);
            energy += out.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(energy > 100.0, "decoded audio is not silent ({energy})");
    }

    #[test]
    fn the_silent_packet_is_10_ms_of_silence() {
        let mut decoder = opus::Decoder::new(SAMPLE_RATE, Channels::Stereo).unwrap();
        let mut out = [1f32; 4 * FRAME_SAMPLES * CHANNELS];
        let n = decoder
            .decode_float(&ws_proto::SILENT_OPUS, &mut out, false)
            .unwrap();
        assert_eq!(n, FRAME_SAMPLES);
        assert_eq!(n as u64 * 1_000 / 48, ws_proto::SILENT_OPUS_MICROS);
        let peak = out[..n * CHANNELS].iter().fold(0f32, |p, s| p.max(s.abs()));
        assert!(peak < 1e-6, "{peak}");
    }

    #[test]
    fn timestamps_follow_samples_not_read_jitter() {
        let mut enc = OpusFrameEncoder::new(DEFAULT_BITRATE).unwrap();
        let start = Instant::now();
        let _ = micros_mono(start);
        let mut frames = vec![];
        // 10 ms buffers read 0-3 ms late, as a woken thread does.
        for (i, late) in [0u64, 3, 1, 2, 0, 3].iter().enumerate() {
            let at = start + Duration::from_millis(i as u64 * 10 + late);
            enc.push(&vec![0.1f32; FRAME_SAMPLES * CHANNELS], at, |f| {
                frames.push(f)
            })
            .unwrap();
        }
        let gaps: Vec<_> = frames
            .windows(2)
            .map(|w| w[1].capture_time - w[0].capture_time)
            .collect();
        assert!(gaps.iter().all(|&g| g == 10_000), "{gaps:?}");

        // A real gap (a stall) puts timestamps back on the wall clock.
        let late = start + Duration::from_millis(500);
        enc.push(&vec![0.1f32; FRAME_SAMPLES * CHANNELS], late, |f| {
            frames.push(f)
        })
        .unwrap();
        assert_eq!(frames.last().unwrap().capture_time, micros_mono(late));

        let before = frames.last().unwrap().capture_time;
        enc.push(&vec![0.1f32; FRAME_SAMPLES * CHANNELS], start, |f| {
            frames.push(f)
        })
        .unwrap();
        assert_eq!(frames.last().unwrap().capture_time, before + 10_000);
    }

    /// Full-scale noise, independent in each channel, between silences and hard clicks: what
    /// pushes a VBR encoder's frames furthest above its average.
    fn worst_case(samples: usize) -> Vec<f32> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        (0..samples * CHANNELS)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let noise = (state >> 40) as f32 / (1u64 << 23) as f32 - 1.0;
                match (i / (CHANNELS * 1920)) % 3 {
                    0 => noise,
                    1 => noise.signum(),
                    _ if i % 9600 < 64 => 1.0,
                    _ => 0.0,
                }
            })
            .collect()
    }

    /// Encodes worst-case audio at every bitrate and frame length, checking that each packet
    /// decodes to a whole frame and is at most `limit` bytes; returns the largest at 20 ms.
    fn every_packet_is_at_most(limit: usize, redundant: bool) -> usize {
        let audio = worst_case(48_000 / 2);
        let flag = Arc::new(AtomicBool::new(redundant));
        let mut out = vec![0f32; 960 * CHANNELS];
        let mut largest_20ms = 0;
        for ms in FRAME_MS {
            for kbps in 32..=510 {
                let mut enc = OpusFrameEncoder::new(kbps * 1000).unwrap();
                enc.set_frame_ms(ms).unwrap();
                enc.follow_redundancy(flag.clone());
                let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
                enc.push(&audio, Instant::now(), |p| {
                    let len = p.data.len();
                    assert!(len <= limit, "{len} bytes at {kbps} kb/s {ms} ms");
                    let decoded = dec.decode_float(&p.data, &mut out, false).unwrap();
                    assert_eq!(decoded, ms as usize * 48, "at {kbps} kb/s {ms} ms");
                    if ms == 20 {
                        largest_20ms = largest_20ms.max(len);
                    }
                })
                .unwrap();
            }
        }
        largest_20ms
    }

    #[test]
    fn no_packet_outgrows_what_the_transport_sends_whole() {
        // At 20 ms the top bitrates would be larger: the cap is what holds them.
        let largest = every_packet_is_at_most(MAX_PACKET_BYTES, false);
        assert_eq!(largest, MAX_PACKET_BYTES);
    }

    #[test]
    fn under_redundancy_two_frames_fit_one_packet() {
        let largest = every_packet_is_at_most(MAX_REDUNDANT_FRAME_BYTES, true);
        assert_eq!(largest, MAX_REDUNDANT_FRAME_BYTES);
        const { assert!(2 * MAX_REDUNDANT_FRAME_BYTES + 5 <= MAX_PACKET_BYTES) };
    }

    #[test]
    fn redundancy_changes_nothing_while_off_and_takes_effect_on_the_next_frame() {
        let audio = worst_case(960);
        let flag = Arc::new(AtomicBool::new(false));
        let mut enc = OpusFrameEncoder::new(510_000).unwrap();
        enc.set_frame_ms(20).unwrap();
        enc.follow_redundancy(flag.clone());
        let mut sizes = vec![];
        for on in [false, true, false] {
            flag.store(on, Ordering::Relaxed);
            enc.push(&audio, Instant::now(), |p| sizes.push(p.data.len()))
                .unwrap();
        }
        assert!(sizes[0] > MAX_REDUNDANT_FRAME_BYTES);
        assert!(sizes[1] <= MAX_REDUNDANT_FRAME_BYTES);
        assert!(sizes[2] > MAX_REDUNDANT_FRAME_BYTES);
    }

    #[test]
    fn switches_to_20ms_frames_at_a_frame_boundary() {
        let mut enc = OpusFrameEncoder::new(DEFAULT_BITRATE).unwrap();
        let start = Instant::now();
        let _ = micros_mono(start);
        let mut packets = vec![];
        enc.push(&vec![0.1f32; 240 * CHANNELS], start, |f| packets.push(f))
            .unwrap();
        enc.set_frame_ms(20).unwrap();
        assert!(enc.set_frame_ms(15).is_err());
        enc.push(&vec![0.1f32; 2160 * CHANNELS], start, |f| packets.push(f))
            .unwrap();
        assert_eq!(packets.len(), 3);
        assert_eq!(enc.pending_samples(), 0);
        assert_eq!(packets[1].capture_time - packets[0].capture_time, 10_000);
        assert_eq!(packets[2].capture_time - packets[1].capture_time, 20_000);
        let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut out = vec![0f32; 960 * CHANNELS];
        assert_eq!(
            dec.decode_float(&packets[2].data, &mut out, false).unwrap(),
            960
        );
    }
}
