use bytes::Bytes;

use crate::MicrosMono;

/// Direction of an audio stream, from the host's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDirection {
    /// Host speakers -> browser.
    Playback,
    /// Browser microphone -> host virtual mic.
    Capture,
}

/// 10 ms of silence as a stereo Opus packet.
pub const SILENT_OPUS: [u8; 3] = [0xf4, 0xff, 0xfe];
pub const SILENT_OPUS_MICROS: u64 = 10_000;

/// One Opus packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub direction: AudioDirection,
    pub sequence: u64,
    pub capture_time: MicrosMono,
    pub sample_rate: u32,
    pub channels: u8,
    pub data: Bytes,
}
