//! Slices 48 kHz stereo into 10 ms (or 20 ms) frames and encodes each one with Opus.
//!
//! The encoder uses Opus DTX (discontinuous transmission) for digital silence. Game audio is often
//! just that (a desktop with nothing playing, a paused game), and without DTX every 10 ms of it
//! still becomes a full packet: 100 packets/s for as long as a browser is connected, each one an
//! SRTP encrypt, a socket send, a NetEq decode and radio time on a phone. With DTX libopus codes the
//! first 200 ms of silence normally, then answers each frame with a 1-byte packet (just the TOC) and
//! a normal refresh frame every 400 ms. Those 1-byte packets are what we drop, much as WebRTC's own
//! Opus wrapper does (`WebRtcOpus_Encode`): the first three of each run are sent, so the
//! browser's NetEq knows the sender went into DTX and plays comfort noise instead of counting the
//! gap as loss and concealing it; the rest are not. Silence then costs about 10 packets/s (each
//! refresh frame and the 1-byte packets after it) instead of 100.
//!
//! WebRTC sends one such packet per run. One is not enough here (G-D22): NetEq learns of the gap
//! from that packet alone, so losing it probably has the whole gap concealed (concealment rose with
//! DTX on lossy links; the cause is inferred from a model of NetEq). And while audio goes out
//! twice (RFC 2198 RED), the first packet of the sound after the gap carries a second copy of it,
//! which sends NetEq back into comfort noise and adds some 30 ms of delay. Three in consecutive
//! frames leave a spare, and let the transport send the third outside RED, which clears its history
//! before the sound returns (`write_audio` in the transport's `session.rs`).
//!
//! DTX is armed frame by frame, only when every sample is digitally silent (`is_silent`, G-D22).
//! Left on, libopus also takes quiet sound for inactivity: after something loud, noise at -50 dBFS
//! lost over 90% of its frames and came out some 30 dB too quiet, which mutes a quiet scene after a
//! loud one. Switching DTX off also restarts libopus' count of inactive time.
//!
//! It is armed only once the silence has lasted [`DTX_AFTER`] (G-D25). Going into DTX and out again
//! makes NetEq re-time the sound that follows, so sound with short silences in it (a beep a second)
//! had about 17 ms more playout delay on a lossy link, for silences too short to save much. Long
//! ones, where the packets are, keep nearly all of the saving: DTX starts 2.2 s into them, libopus
//! coding its first 200 ms as always.
//!
//! And never while packets go out twice (G-D26). On a lossy link with RED on, sound after a DTX gap
//! still played some 16 ms later than NetEq aimed for, against 4 ms without DTX. RED stays on only
//! where the link loses packets, so a clean link keeps the saving. The host hears of a change of RED
//! up to a second late; the three packets above are for that time.
//!
//! Nothing changes when sound starts again: its first frame is not silent, so it is coded with DTX
//! off as a normal frame, and what follows are full packets. Timestamps keep following the sample
//! count through a gap, so the packet after one carries the RTP time of its own first sample and the
//! browser sees an RTP timestamp jump with consecutive sequence numbers, which is what RFC 7587
//! describes for Opus DTX. [`AudioPacket::sequence`] counts packets sent, so a gap is never mistaken
//! for loss.
//!
//! Measurement switch (GOAL-50 lever E9, G-D14): `WS_G50_DTX=old`, read once per process, turns DTX
//! off and sends every frame, exactly as before, so one binary can run both arms of a paired run.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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
/// libopus answers a frame it leaves out under DTX with a packet this long or shorter (the TOC
/// byte); per the Opus API docs such a packet need not be sent.
const DTX_PACKET_MAX: usize = 2;
/// DTX packets sent at the start of each DTX run, one per frame: on going quiet and after each
/// refresh frame (see the module docs for why three). The transport sends the third outside RED, so
/// fewer would leave a copy of one in the first packet of the sound after the gap.
pub const DTX_LEAD: u32 = 3;
/// How long the sound has been digitally silent before DTX is armed (see the module docs).
pub const DTX_AFTER: Duration = Duration::from_secs(2);
/// The largest sample that still counts as digital silence: half a step of 24-bit audio, which is
/// also where libopus draws the line for float input.
const SILENCE_PEAK: f32 = 1.0 / (1 << 24) as f32;

/// Whether Opus DTX is on in this process: yes unless the measurement switch `WS_G50_DTX=old` is
/// set (see the module docs). Read once.
fn dtx_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = dtx_from_switch(std::env::var("WS_G50_DTX").ok().as_deref());
        if !on {
            tracing::info!("WS_G50_DTX=old: Opus DTX off, every audio frame is sent");
        }
        on
    })
}

/// DTX is on unless the switch says `old`.
fn dtx_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// Whether every sample is digitally silent, so that leaving the frame out loses nothing. A NaN is
/// not silence: such a frame is coded like any other.
fn is_silent(samples: &[f32]) -> bool {
    samples.iter().all(|s| s.abs() <= SILENCE_PEAK)
}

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
    /// Digital silence goes into Opus DTX (see the module docs).
    dtx: bool,
    /// Samples per channel of digital silence up to the end of the last frame.
    silent_samples: u64,
    /// What libopus' own DTX setting is now: on from [`DTX_AFTER`] into a silence to its end, except
    /// while packets go out twice.
    dtx_armed: bool,
    /// DTX frames in a row up to the last one; only the first [`DTX_LEAD`] are sent.
    dtx_run: u32,
    /// Frames left out under DTX, since the encoder was made.
    dtx_skipped: u64,
}

impl OpusFrameEncoder {
    pub fn new(bitrate: u32) -> Result<Self, AudioError> {
        Self::with_dtx(bitrate, dtx_on())
    }

    /// Like [`Self::new`] with another Opus application and without DTX, for
    /// `examples/audio-quality`: it decodes packet `i` as frame `i`, which only holds while every
    /// frame is sent, and scores the codec rather than what silence costs.
    pub fn with_application(bitrate: u32, application: Application) -> Result<Self, AudioError> {
        Self::build(bitrate, application, false)
    }

    /// [`Self::new`] with DTX on or off regardless of the measurement switch.
    fn with_dtx(bitrate: u32, dtx: bool) -> Result<Self, AudioError> {
        Self::build(bitrate, Application::LowDelay, dtx)
    }

    fn build(bitrate: u32, application: Application, dtx: bool) -> Result<Self, AudioError> {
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
            dtx,
            silent_samples: 0,
            // libopus starts with it off.
            dtx_armed: false,
            dtx_run: 0,
            dtx_skipped: 0,
        })
    }

    /// The codec itself, for `examples/audio-quality` to read its delay and try settings the host
    /// leaves at their defaults.
    pub fn codec_mut(&mut self) -> &mut Encoder {
        &mut self.encoder
    }

    /// Whenever `redundant` is set, leaves DTX off and keeps frames within
    /// [`MAX_REDUNDANT_FRAME_BYTES`], which lowers the bitrate if it was above about 220 kb/s with
    /// 20 ms frames (440 with 10 ms).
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
                self.arm_dtx()?;
                let len = self
                    .encoder
                    .encode_float(&self.pending, &mut self.packet[..room])?;
                let wall = micros_mono(self.pending_start.take().unwrap_or(captured_at));
                // Stamped whether or not it is sent, so the sample clock runs on through a DTX gap
                // and the next packet sent carries its own capture time.
                let capture_time = self.stamp(wall, self.frame_samples);
                if self.send(len) {
                    // For the `audio_latency` line, which is about sound. Not `capture_time`: the
                    // sample clock may be a little off real time.
                    if ws_diag::enabled() && !is_silent(&self.pending) {
                        ws_diag::audio_latency::captured(capture_time, wall);
                    }
                    emit(AudioPacket {
                        direction: AudioDirection::Playback,
                        sequence: self.next_sequence,
                        capture_time,
                        sample_rate: SAMPLE_RATE,
                        channels: CHANNELS as u8,
                        data: Bytes::copy_from_slice(&self.packet[..len]),
                    });
                    self.next_sequence += 1;
                } else {
                    self.dtx_skipped += 1;
                }
                self.pending.clear();
                self.frame_samples = self.next_frame_samples;
            }
        }
        Ok(())
    }

    /// Sets libopus' DTX for the frame about to be encoded: on if it is digitally silent, so was
    /// all of the [`DTX_AFTER`] before it, and packets go out once; else off (see the module docs).
    /// Never touched with DTX off for this encoder.
    fn arm_dtx(&mut self) -> Result<(), AudioError> {
        if !self.dtx {
            return Ok(());
        }
        let silent = is_silent(&self.pending);
        let arm = silent
            && !self.redundant.load(Ordering::Relaxed)
            && self.silent_samples >= DTX_AFTER.as_millis() as u64 * u64::from(SAMPLE_RATE) / 1000;
        self.silent_samples = if silent {
            self.silent_samples + self.frame_samples as u64
        } else {
            0
        };
        if arm != self.dtx_armed {
            self.encoder.set_dtx(arm)?;
            self.dtx_armed = arm;
        }
        Ok(())
    }

    /// Whether a just-encoded packet of `len` bytes goes out. Of a run of DTX packets only the
    /// first [`DTX_LEAD`] do, so the decoder learns the sender went quiet (see the module docs).
    fn send(&mut self, len: usize) -> bool {
        if !self.dtx_armed || len > DTX_PACKET_MAX {
            self.dtx_run = 0;
            return true;
        }
        self.dtx_run = self.dtx_run.saturating_add(1);
        self.dtx_run <= DTX_LEAD
    }

    /// Frames encoded but not sent because Opus DTX left them out.
    pub fn dtx_skipped(&self) -> u64 {
        self.dtx_skipped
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

    /// `ms` of a 440 Hz tone at -6 dBFS, interleaved stereo, starting at sample `from`.
    fn tone(from: usize, ms: usize) -> Vec<f32> {
        (from..from + ms * 48)
            .flat_map(|i| {
                let v = 0.5 * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin();
                [v, v]
            })
            .collect()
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

    /// Encodes `samples` (pushed in one go at `start`) and returns what was sent.
    fn encode_all(enc: &mut OpusFrameEncoder, samples: &[f32], start: Instant) -> Vec<AudioPacket> {
        let mut packets = vec![];
        enc.push(samples, start, |p| packets.push(p)).unwrap();
        packets
    }

    #[test]
    fn dtx_sends_a_few_packets_a_second_in_digital_silence() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        let start = Instant::now();
        let _ = micros_mono(start);
        // 5 s of silence: 500 frames of 10 ms.
        let packets = encode_all(&mut enc, &vec![0.0; 5000 * 48 * CHANNELS], start);
        assert_eq!(packets.len() as u64 + enc.dtx_skipped(), 500);
        // DTX is armed after 2 s, and libopus codes the next 200 ms normally before it starts.
        let settled: Vec<_> = packets
            .iter()
            .filter(|p| p.capture_time - packets[0].capture_time >= 2_300_000)
            .collect();
        // 2.7 s of settled silence: a refresh every 410 ms plus the three DTX packets after each,
        // about 10/s against 100/s without DTX.
        assert!(
            settled.len() <= 28,
            "{} packets in 2.7 s of silence",
            settled.len()
        );
        assert!(packets.len() <= 250, "{} packets in 5 s", packets.len());
        // Sequence numbers have no gaps; timestamps stay on the 10 ms sample grid.
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.sequence, i as u64);
            assert_eq!((p.capture_time - packets[0].capture_time) % 10_000, 0);
        }
        // Each DTX run, on going quiet and after every refresh, starts with three DTX packets in
        // consecutive frames, so the browser knows the encoder went quiet even if one is lost; the
        // ones after them don't go out.
        let runs = dtx_runs(&packets);
        assert!(runs.len() > 5, "one at the start and after each refresh");
        for run in &runs {
            assert_eq!(run.len(), DTX_LEAD as usize, "{runs:?}");
            assert!(run.windows(2).all(|w| w[1] - w[0] == 10_000), "{runs:?}");
        }
    }

    /// The capture times of the DTX packets among `packets`, split into runs with no other packet
    /// between them.
    fn dtx_runs(packets: &[AudioPacket]) -> Vec<Vec<MicrosMono>> {
        packets
            .chunk_by(|a, b| (a.data.len() <= DTX_PACKET_MAX) == (b.data.len() <= DTX_PACKET_MAX))
            .filter(|run| run[0].data.len() <= DTX_PACKET_MAX)
            .map(|run| run.iter().map(|p| p.capture_time).collect())
            .collect()
    }

    /// `ms` of white noise with samples up to `peak`, independent in each channel. Its RMS level is
    /// 4.8 dB under the peak.
    fn noise(ms: usize, peak: f32) -> Vec<f32> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        (0..ms * 48 * CHANNELS)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                peak * ((state >> 40) as f32 / (1u64 << 23) as f32 - 1.0)
            })
            .collect()
    }

    #[test]
    fn quiet_noise_after_a_loud_second_is_never_skipped() {
        // About -50, -70 and -90 dBFS: with DTX left on, libopus skipped over 90% of each.
        for peak in [5.5e-3, 5.5e-4, 5.5e-5] {
            let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
            let mut samples = noise(1000, 0.43);
            samples.extend(noise(3000, peak));
            let packets = encode_all(&mut enc, &samples, Instant::now());
            assert_eq!(packets.len(), 400, "peak {peak}");
            assert_eq!(enc.dtx_skipped(), 0, "peak {peak}");
            assert!(packets.iter().all(|p| p.data.len() > DTX_PACKET_MAX));
        }
    }

    #[test]
    fn silence_after_a_loud_second_is_skipped_and_quiet_noise_ends_it() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        let start = Instant::now();
        let _ = micros_mono(start);
        let mut samples = noise(1000, 0.43);
        samples.extend(vec![0.0; 3000 * 48 * CHANNELS]);
        samples.extend(noise(1000, 5.5e-3));
        let packets = encode_all(&mut enc, &samples, start);
        // The first 2 s of the silence are sent, and libopus codes 200 ms more before its first DTX
        // frame.
        assert!(enc.dtx_skipped() > 60, "{} skipped", enc.dtx_skipped());
        let silent_from = micros_mono(start) + 1_000_000;
        assert_eq!(dtx_runs(&packets)[0][0], silent_from + 2_200_000);
        // All of the quiet noise is sent, coded.
        let noise_from = silent_from + 3_000_000;
        let quiet: Vec<_> = packets
            .iter()
            .filter(|p| p.capture_time >= noise_from)
            .collect();
        assert_eq!(quiet.len(), 100);
        assert!(quiet.iter().all(|p| p.data.len() > DTX_PACKET_MAX));
    }

    #[test]
    fn short_silences_between_sounds_are_sent_in_full() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        // 100 ms of sound every 2 s: no silence reaches DTX_AFTER, and they must not add up.
        let mut samples = vec![];
        for i in 0..4 {
            samples.extend(tone(i * 2000 * 48, 100));
            samples.extend(vec![0.0; 1900 * 48 * CHANNELS]);
        }
        let packets = encode_all(&mut enc, &samples, Instant::now());
        assert_eq!(packets.len(), 800);
        assert_eq!(enc.dtx_skipped(), 0);
    }

    #[test]
    fn silence_is_sent_in_full_while_packets_go_out_twice() {
        let flag = Arc::new(AtomicBool::new(true));
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        enc.follow_redundancy(flag.clone());
        let start = Instant::now();
        let silence = vec![0.0; 4000 * 48 * CHANNELS];
        let at = |s| start + Duration::from_secs(s);
        assert_eq!(encode_all(&mut enc, &silence, start).len(), 400);
        // It goes into DTX once they go out once, and comes back out if that changes in a silence.
        flag.store(false, Ordering::Relaxed);
        assert!(encode_all(&mut enc, &silence, at(4)).len() < 80);
        flag.store(true, Ordering::Relaxed);
        let packets = encode_all(&mut enc, &silence, at(8));
        assert_eq!(packets.len(), 400);
        assert!(packets.iter().all(|p| p.data.len() > DTX_PACKET_MAX));
    }

    #[test]
    fn only_digital_silence_counts_as_silent() {
        assert!(is_silent(&[0.0; 960]));
        assert!(is_silent(&[-0.0, SILENCE_PEAK, -SILENCE_PEAK]));
        // One sample over the line anywhere in the frame is sound.
        assert!(!is_silent(&[0.0, 0.0, 2.0 * SILENCE_PEAK]));
        assert!(!is_silent(&[-2.0 * SILENCE_PEAK, 0.0, 0.0]));
        assert!(!is_silent(&[0.0, f32::NAN]));
    }

    #[test]
    fn dtx_sends_every_frame_of_sound() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        let packets = encode_all(&mut enc, &tone(0, 2000), Instant::now());
        assert_eq!(packets.len(), 200);
        assert_eq!(enc.dtx_skipped(), 0);
        assert!(packets.iter().all(|p| p.data.len() > DTX_PACKET_MAX));
    }

    #[test]
    fn without_dtx_silence_is_sent_frame_by_frame() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, false).unwrap();
        let packets = encode_all(&mut enc, &vec![0.0; 3000 * 48 * CHANNELS], Instant::now());
        assert_eq!(packets.len(), 300);
        assert_eq!(enc.dtx_skipped(), 0);
        assert!(packets.iter().all(|p| p.data.len() > DTX_PACKET_MAX));
    }

    #[test]
    fn sound_after_silence_starts_with_full_frames_at_their_own_time() {
        let mut enc = OpusFrameEncoder::with_dtx(DEFAULT_BITRATE, true).unwrap();
        let start = Instant::now();
        let _ = micros_mono(start);
        let mut samples = vec![0.0; 3000 * 48 * CHANNELS];
        samples.extend(tone(0, 200));
        let packets = encode_all(&mut enc, &samples, start);
        assert!(enc.dtx_skipped() > 0, "the silence went into DTX");
        let onset = micros_mono(start) + 3_000_000;
        let sound: Vec<_> = packets.iter().filter(|p| p.capture_time >= onset).collect();
        // Every frame of the tone is sent, the first at the tone's own capture time, and each one is
        // a full frame that decodes to sound.
        assert_eq!(sound.len(), 20);
        assert_eq!(sound[0].capture_time, onset);
        let mut dec = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut out = vec![0f32; FRAME_SAMPLES * CHANNELS];
        for p in &packets {
            if p.capture_time < onset {
                let _ = dec.decode_float(&p.data, &mut out, false).unwrap();
            }
        }
        let mut energy = 0.0;
        for p in &sound {
            assert!(p.data.len() > DTX_PACKET_MAX);
            assert_eq!(
                dec.decode_float(&p.data, &mut out, false).unwrap(),
                FRAME_SAMPLES
            );
            energy += out.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(energy > 1000.0, "the tone decodes ({energy})");
    }

    #[test]
    fn the_switch_turns_dtx_off_only_for_old() {
        assert!(dtx_from_switch(None));
        assert!(dtx_from_switch(Some("")));
        assert!(dtx_from_switch(Some("new")));
        assert!(!dtx_from_switch(Some("old")));
        assert!(!dtx_from_switch(Some(" OLD ")));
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
