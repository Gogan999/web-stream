use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{ByeReason, CursorShape, DecoderSupport, DisplayId, DisplayInfo, VideoConfig};

/// Identifies a file the host has offered this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileId(pub u64);

impl FileId {
    /// Ids stay below 2^53.
    pub const MAX: u64 = (1 << 53) - 1;
}

/// Most file bytes in one message on the `file` channel.
pub const FILE_CHUNK_MAX: usize = 16 * 1024;
/// Bytes of a file chunk's header: the [`FileId`] then the offset of the first byte, both
/// big-endian `u64`.
pub const FILE_CHUNK_HEADER: usize = 16;
/// Most bytes the sender keeps in flight past the receiver's last ack ([`ClientControl::FileAck`]).
pub const FILE_WINDOW: u64 = 1024 * 1024;

/// One binary message on the `file` channel: header, then the bytes of the file from `offset` on.
pub fn file_chunk(id: FileId, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER + data.len());
    out.extend_from_slice(&id.0.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// The parts of a [`file_chunk`]; `None` if it is too short.
pub fn parse_file_chunk(msg: &[u8]) -> Option<(FileId, u64, &[u8])> {
    let id = u64::from_be_bytes(msg.get(..8)?.try_into().ok()?);
    let offset = u64::from_be_bytes(msg.get(8..16)?.try_into().ok()?);
    Some((FileId(id), offset, &msg[FILE_CHUNK_HEADER..]))
}

/// Messages on the reliable `control` data channel, browser -> host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ClientControl {
    ListDisplays,
    SelectDisplay {
        id: DisplayId,
    },
    /// Also stream this display, as a second video track (`None` stops it).
    SelectSecondDisplay {
        id: Option<DisplayId>,
    },
    /// Ask for an IDR, e.g. after the decoder saw a gap.
    RequestKeyframe,
    SetVideoConfig {
        config: VideoConfig,
    },
    /// What this browser decodes, and whether the host picks the codec (`auto`) or keeps
    /// [`VideoConfig::codec`].
    Decoders {
        decoders: Vec<DecoderSupport>,
        auto: bool,
    },
    SetMicEnabled {
        enabled: bool,
    },
    /// Game audio quality.
    SetAudioConfig {
        bitrate_kbps: Option<u32>,
        frame_ms: Option<u32>,
    },
    /// Change the streamed display's desktop resolution to the largest it supports within `width` x
    /// `height` (the browser's screen).
    SetHostResolution {
        width: u32,
        height: u32,
    },
    /// Put every display this session changed back to its own resolution.
    RestoreHostResolution,
    /// Ask for a file the host offered with [`HostControl::FileOffer`]; any other id is rejected.
    RequestFile {
        id: FileId,
    },
    /// The browser has stored the first `received` bytes of a requested file.
    FileAck {
        id: FileId,
        received: u64,
    },
    /// Stop sending a requested file.
    CancelFile {
        id: FileId,
    },
    /// Send the host a file, if it accepts them ([`HostControl::Uploads`]).
    UploadFile {
        id: FileId,
        name: String,
        size: u64,
    },
    /// Stop sending a file to the host; it deletes what it has.
    CancelUpload {
        id: FileId,
    },
    /// Whether to send [`HostControl::CursorPosition`].
    SetCursorPositions {
        enabled: bool,
    },
    Ping {
        client_time_ms: f64,
    },
    /// How the browser is coping, about once a second while video runs.
    ClientStats(ClientStats),
    /// Ctrl+Alt+Del: the host asks Windows for the secure attention sequence.
    SecureAttention,
    /// Update the host to the latest `main` and restart it, as `scripts\update.ps1` on the host
    /// would.
    UpdateHost,
    /// Put this text on the host's clipboard.
    SetClipboard {
        text: String,
    },
}

/// Most bytes of UTF-8 text the clipboard sync carries in one message.
pub const CLIPBOARD_MAX: usize = 256 * 1024;

/// Messages on the reliable `control` data channel, host -> browser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum HostControl {
    Displays {
        displays: Vec<DisplayInfo>,
        active: Option<DisplayId>,
        /// The display on the second video track, if any.
        #[serde(default)]
        second: Option<DisplayId>,
    },
    /// The second video track now shows this display, or is off.
    SecondDisplay {
        id: Option<DisplayId>,
    },
    DisplayChanged {
        id: DisplayId,
        config: VideoConfig,
        /// The host picked `config.codec` from the browser's [`ClientControl::Decoders`].
        #[serde(default)]
        auto_codec: bool,
    },
    Pong {
        client_time_ms: f64,
    },
    /// A file the host user chose to share; the client may request it by id.
    FileOffer {
        id: FileId,
        name: String,
        size: u64,
    },
    /// The host user stopped sharing the file: it can't be requested, and a transfer of it stopped.
    FileWithdrawn {
        id: FileId,
    },
    /// Sending a requested file failed.
    FileFailed {
        id: FileId,
        message: String,
    },
    /// Whether the host accepts files from the browser, and how big.
    Uploads {
        enabled: bool,
        max_size: u64,
    },
    /// Send the bytes of [`ClientControl::UploadFile`] `id`.
    UploadAccepted {
        id: FileId,
    },
    /// The host has written the first `received` bytes of the upload.
    UploadAck {
        id: FileId,
        received: u64,
    },
    /// The whole file is on the host, saved as `name` in its folder for received files.
    UploadSaved {
        id: FileId,
        name: String,
    },
    /// The host refused the file or stopped receiving it, and deleted what it had.
    UploadFailed {
        id: FileId,
        message: String,
    },
    /// Whether this browser may update and restart the host ([`ClientControl::UpdateHost`]).
    RemoteUpdate {
        enabled: bool,
    },
    /// What this host can do.
    Capabilities {
        /// The host shares its clipboard (text) with the browser: false when the host user turned
        /// it off (`--no-clipboard`) or the host cannot open the Windows clipboard in its session
        /// (probed at start).
        clipboard: bool,
        /// Ctrl+Alt+Del works ([`ClientControl::SecureAttention`]): the host runs as the web-stream
        /// service.
        sas: bool,
        /// The PC's name, for the page title and the not-connected screen.
        host_name: String,
        /// The host program's version.
        version: String,
    },
    /// How an update this browser started is going.
    UpdateStatus {
        state: UpdateState,
        message: String,
    },
    /// The host's clipboard text changed, sent only while a browser is connected and sharing is on.
    Clipboard {
        text: String,
    },
    /// Answer to [`ClientControl::SetClipboard`]: the host has written the text (`ok`), or could
    /// not.
    ClipboardSet {
        ok: bool,
    },
    /// Gamepad rumble, motor strengths 0.0..=1.0.
    Rumble {
        index: u8,
        strong: f32,
        weak: f32,
    },
    /// Sent about once a second while video runs, for the browser's stats overlay and auto-tune.
    VideoStats(VideoStats),
    /// Which part of the chain is limiting the stream now, and what the host did about it.
    Bottleneck(BottleneckReport),
    /// The host pointer changed shape, or was hidden or shown.
    CursorShape(CursorShape),
    /// Where the host pointer's hotspot is, in desktop pixels from the streamed display's top-left
    /// corner.
    CursorPosition {
        x: i32,
        y: i32,
    },
    /// The mic the browser turned on can't play on the host.
    MicUnavailable {
        message: String,
    },
    Error {
        message: String,
    },
    /// The session is over, as signaling's `bye`: sent here once the browser has handed signaling
    /// off ([`crate::ClientSignal::Handoff`]), just before the host closes the peer connection.
    Bye {
        reason: ByeReason,
    },
}

/// See [`HostControl::UpdateStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateState {
    /// The build runs; the host restarts when it succeeds.
    Started,
    /// The script ended without restarting the host, e.g. already up to date.
    Finished,
    /// The script failed; the old build keeps running.
    Failed,
}

/// The host's side of the stream over the last stats interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoStats {
    /// Bitrate the encoder is set to now.
    pub encoder_kbps: u32,
    /// The browser's bitrate setting, or the codec's limit if that is lower: the most the encoder
    /// may use.
    pub max_kbps: u32,
    /// What the network is estimated to carry, if known yet.
    pub bwe_kbps: Option<u32>,
    /// Encoded frames handed to the network per second.
    pub fps: f32,
    /// Bitrate of those frames.
    pub sent_kbps: u32,
    /// Average capture-to-encoded time.
    pub encode_ms: f32,
    /// Keyframes asked for in the interval.
    pub keyframe_requests: u32,
    /// Fraction of packets the browser reports lost, 0..=1.
    pub loss: Option<f32>,
    /// Of the keyframe requests, those from the browser: it lost a packet that no resend repaired.
    #[serde(default)]
    pub browser_keyframe_requests: u32,
    #[serde(default)]
    pub late_frames: u32,
    /// Frames dropped for another reason.
    #[serde(default)]
    pub lost_frames: u32,
    /// Packets the host's socket refused.
    #[serde(default)]
    pub send_drops: u32,
    /// Late or dropped frames the encoder skipped over without a keyframe.
    #[serde(default)]
    pub recovered_frames: u32,
}

/// The browser's side of the stream over the last second, from its own stats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStats {
    /// Frames decoded per second.
    pub fps: f32,
    /// Average decode time per frame, if any frame was decoded.
    pub decode_ms: Option<f32>,
    /// Frames the browser decoded but did not show, in the interval.
    #[serde(default)]
    pub dropped: u32,
    /// Times the picture froze in the interval.
    #[serde(default)]
    pub freezes: u32,
    /// The page is in the background.
    #[serde(default)]
    pub hidden: bool,
    /// How sound played; `None` from an older page, with no sound to report on, or if any of it
    /// can't be read.
    #[serde(default, deserialize_with = "audio_or_none")]
    pub audio: Option<ClientAudio>,
}

/// A figure about sound that can't be read must not cost the host the rest of the report, which it
/// steers the picture by.
fn audio_or_none<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ClientAudio>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Audio {
        Good(ClientAudio),
        Bad(IgnoredAny),
    }
    Ok(match Audio::deserialize(d)? {
        Audio::Good(audio) => Some(audio),
        Audio::Bad(IgnoredAny) => None,
    })
}

/// The browser's sound over the interval, from its audio receiver's counters. `None` is a counter
/// it doesn't have, which is not the same as 0.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientAudio {
    /// What the figures cover: more than a second if the page slept.
    pub interval_ms: Option<u32>,
    /// Sound made up for packets that were missing when they were due.
    pub concealed_ms: Option<u32>,
    /// Of that, how much was silence.
    pub silent_ms: Option<u32>,
    /// Times that happened.
    pub events: Option<u32>,
    /// Packets that came but were not played: too late, too early or with the wrong timestamp.
    pub discarded: Option<u32>,
    /// Packets that never came.
    pub lost: Option<u32>,
    /// Sound stretched to fill the buffer up.
    pub inserted_ms: Option<u32>,
    /// Sound squeezed to drain it.
    pub removed_ms: Option<u32>,
    /// Average time sound waited in the buffer.
    pub buffer_ms: Option<u32>,
}

/// What limits the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Limiter {
    /// Nothing: the stream keeps up.
    #[default]
    None,
    /// The link: frames are late or dropped, or packets are lost.
    Network,
    /// The host's encoder takes longer than a frame.
    HostEncode,
    /// The browser decodes or shows frames slower than they arrive.
    ClientDecode,
}

/// See [`HostControl::Bottleneck`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BottleneckReport {
    pub limiter: Limiter,
    /// What was seen, in a short sentence for the stats overlay.
    pub detail: String,
    /// The size the host encodes at now, percent of the browser's asked size.
    pub scale_percent: u32,
    /// Of that, how much is lost to relieving the limiter above.
    pub relieving: bool,
    /// What the size is being held down for.
    #[serde(default)]
    pub relieving_for: Limiter,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_messages_shape() {
        let msg: ClientControl = serde_json::from_str(
            r#"{"type":"decoders","decoders":[{"codec":"h265","smooth":true,"powerEfficient":false}],"auto":true}"#,
        )
        .unwrap();
        assert_eq!(
            msg,
            ClientControl::Decoders {
                decoders: vec![DecoderSupport {
                    codec: crate::VideoCodec::H265,
                    smooth: true,
                    power_efficient: false,
                }],
                auto: true,
            }
        );
        let old: HostControl = serde_json::from_str(
            r#"{"type":"displayChanged","id":0,"config":{"codec":"h264","width":1920,"height":1080,"fps":60,"bitrateKbps":20000}}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            HostControl::DisplayChanged {
                auto_codec: false,
                ..
            }
        ));
        let json = serde_json::to_value(HostControl::DisplayChanged {
            id: DisplayId(1),
            config: VideoConfig {
                codec: crate::VideoCodec::Av1,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20000,
                quality: Default::default(),
                keyframe_scale: crate::DEFAULT_KEYFRAME_SCALE,
                recover_drops: true,
                min_scale_percent: 0,
            },
            auto_codec: true,
        })
        .unwrap();
        assert_eq!(json["autoCodec"], true);
        assert_eq!(json["config"]["codec"], "av1");
    }

    #[test]
    fn client_stats_shape() {
        // An older page sends no `audio`.
        let old: ClientControl = serde_json::from_str(
            r#"{"type":"clientStats","fps":60,"decodeMs":4.5,"dropped":1,"freezes":0,"hidden":false}"#,
        )
        .unwrap();
        let mut stats = ClientStats {
            fps: 60.0,
            decode_ms: Some(4.5),
            dropped: 1,
            freezes: 0,
            hidden: false,
            audio: None,
        };
        assert_eq!(old, ClientControl::ClientStats(stats.clone()));

        // A missing counter is not 0, and one this host doesn't know does no harm.
        let new: ClientControl = serde_json::from_str(
            r#"{"type":"clientStats","fps":60,"decodeMs":4.5,"dropped":1,"audio":{"intervalMs":1000,"concealedMs":40,"silentMs":10,"events":2,"lost":0,"insertedMs":5,"removedMs":6,"bufferMs":60,"later":1.5},"later":true}"#,
        )
        .unwrap();
        stats.audio = Some(ClientAudio {
            interval_ms: Some(1000),
            concealed_ms: Some(40),
            silent_ms: Some(10),
            events: Some(2),
            discarded: None,
            lost: Some(0),
            inserted_ms: Some(5),
            removed_ms: Some(6),
            buffer_ms: Some(60),
        });
        let stats = ClientControl::ClientStats(stats);
        assert_eq!(new, stats);
        let json = serde_json::to_string(&stats).unwrap();
        assert_eq!(serde_json::from_str::<ClientControl>(&json).unwrap(), stats);
    }

    #[test]
    fn bad_audio_figures_leave_the_rest_of_the_stats() {
        for audio in [
            r#"{"events":2,"bufferMs":1.5}"#,
            r#"{"events":2,"bufferMs":-1}"#,
            r#"{"events":2,"bufferMs":4294967296}"#,
            r#"{"events":2,"bufferMs":"60"}"#,
            r#"{"events":2,"bufferMs":{}}"#,
            r#""none""#,
            "7",
            "null",
        ] {
            let json = format!(
                r#"{{"type":"clientStats","fps":60,"decodeMs":4.5,"audio":{audio},"dropped":1}}"#
            );
            let msg: ClientControl = serde_json::from_str(&json).expect(audio);
            assert_eq!(
                msg,
                ClientControl::ClientStats(ClientStats {
                    fps: 60.0,
                    decode_ms: Some(4.5),
                    dropped: 1,
                    freezes: 0,
                    hidden: false,
                    audio: None,
                }),
                "{audio}"
            );
        }
    }

    #[test]
    fn an_older_host_reads_stats_with_audio() {
        // `ClientStats` as it was before `audio`.
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "camelCase")]
        enum Old {
            ClientStats(OldStats),
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OldStats {
            fps: f32,
            decode_ms: Option<f32>,
        }
        let Old::ClientStats(s) = serde_json::from_str(
            r#"{"type":"clientStats","fps":60,"decodeMs":4.5,"audio":{"events":2}}"#,
        )
        .unwrap();
        assert_eq!((s.fps, s.decode_ms), (60.0, Some(4.5)));
    }

    #[test]
    fn secure_attention_shape() {
        let msg: ClientControl = serde_json::from_str(r#"{"type":"secureAttention"}"#).unwrap();
        assert_eq!(msg, ClientControl::SecureAttention);
    }

    #[test]
    fn update_messages_shape() {
        let msg: ClientControl = serde_json::from_str(r#"{"type":"updateHost"}"#).unwrap();
        assert_eq!(msg, ClientControl::UpdateHost);
        assert_eq!(
            serde_json::to_string(&HostControl::Capabilities {
                clipboard: false,
                sas: true,
                host_name: "PC".into(),
                version: "1.0.0".into(),
            })
            .unwrap(),
            r#"{"type":"capabilities","clipboard":false,"sas":true,"hostName":"PC","version":"1.0.0"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::RemoteUpdate { enabled: true }).unwrap(),
            r#"{"type":"remoteUpdate","enabled":true}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::UpdateStatus {
                state: UpdateState::Started,
                message: "m".into()
            })
            .unwrap(),
            r#"{"type":"updateStatus","state":"started","message":"m"}"#
        );
    }

    #[test]
    fn clipboard_messages_shape() {
        let msg: ClientControl =
            serde_json::from_str(r#"{"type":"setClipboard","text":"h\u00e9"}"#).unwrap();
        assert_eq!(
            msg,
            ClientControl::SetClipboard {
                text: "h\u{e9}".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&HostControl::Clipboard { text: "x".into() }).unwrap(),
            r#"{"type":"clipboard","text":"x"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::ClipboardSet { ok: false }).unwrap(),
            r#"{"type":"clipboardSet","ok":false}"#
        );
    }

    #[test]
    fn file_request_is_by_id() {
        let json = r#"{"type":"requestFile","id":7}"#;
        let msg: ClientControl = serde_json::from_str(json).unwrap();
        assert_eq!(msg, ClientControl::RequestFile { id: FileId(7) });
        assert!(
            serde_json::from_str::<ClientControl>(r#"{"type":"requestFile","path":"C:/x"}"#)
                .is_err()
        );
    }

    #[test]
    fn file_messages_shape() {
        let ack: ClientControl =
            serde_json::from_str(r#"{"type":"fileAck","id":7,"received":262144}"#).unwrap();
        assert_eq!(
            ack,
            ClientControl::FileAck {
                id: FileId(7),
                received: 262_144
            }
        );
        let cancel: ClientControl =
            serde_json::from_str(r#"{"type":"cancelFile","id":7}"#).unwrap();
        assert_eq!(cancel, ClientControl::CancelFile { id: FileId(7) });
        assert_eq!(
            serde_json::to_string(&HostControl::FileFailed {
                id: FileId(7),
                message: "gone".into()
            })
            .unwrap(),
            r#"{"type":"fileFailed","id":7,"message":"gone"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::Bye {
                reason: ByeReason::HostShutdown
            })
            .unwrap(),
            r#"{"type":"bye","reason":"host_shutdown"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::FileWithdrawn { id: FileId(7) }).unwrap(),
            r#"{"type":"fileWithdrawn","id":7}"#
        );
    }

    #[test]
    fn upload_messages_shape() {
        let up: ClientControl =
            serde_json::from_str(r#"{"type":"uploadFile","id":1,"name":"a.txt","size":5}"#)
                .unwrap();
        assert_eq!(
            up,
            ClientControl::UploadFile {
                id: FileId(1),
                name: "a.txt".into(),
                size: 5
            }
        );
        assert_eq!(
            serde_json::to_string(&HostControl::Uploads {
                enabled: true,
                max_size: 10
            })
            .unwrap(),
            r#"{"type":"uploads","enabled":true,"maxSize":10}"#
        );
        assert_eq!(
            serde_json::to_string(&HostControl::UploadAck {
                id: FileId(1),
                received: 5
            })
            .unwrap(),
            r#"{"type":"uploadAck","id":1,"received":5}"#
        );
    }

    #[test]
    fn file_chunk_round_trip() {
        let msg = file_chunk(FileId(FileId::MAX), 1 << 40, b"abc");
        assert_eq!(msg.len(), FILE_CHUNK_HEADER + 3);
        assert_eq!(
            parse_file_chunk(&msg),
            Some((FileId(FileId::MAX), 1 << 40, &b"abc"[..]))
        );
        assert_eq!(parse_file_chunk(&msg[..15]), None);
        assert_eq!(
            parse_file_chunk(&msg[..16]),
            Some((FileId(FileId::MAX), 1 << 40, &b""[..]))
        );
    }

    #[test]
    fn rumble_shape() {
        let msg = HostControl::Rumble {
            index: 0,
            strong: 1.0,
            weak: 0.5,
        };
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"type":"rumble","index":0,"strong":1.0,"weak":0.5}"#
        );
    }
}
