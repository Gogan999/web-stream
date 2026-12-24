//! What `audio_path.rs` and the host's `split-audio.rs` send, and how they are driven, in one place
//! so that a difference between their results comes from the path and not from the source.

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ws_audio::encode::OpusFrameEncoder;
use ws_proto::{AudioPacket, DisplayId, EncodedFrame, VideoCodec};
use ws_transport::{Events, Transport, TransportConfig, TransportEvent};

/// Names a file to write every packet to as the encoder made it: `[u64 capture_time us][u32 len]
/// [Opus packet]`, little endian. `audio-quality decode` turns it back into samples.
const PACKETS_ENV: &str = "WS_AUDIO_PACKETS";

/// Samples per channel handed to the encoder at a time, as a capture device would.
const BLOCK: usize = 480;
const VIDEO_FPS: u32 = 60;
/// As the host has it (media.rs): the share of the estimate the encoder is given, its floor, and the
/// room left above the video for everything else.
const BWE_HEADROOM: f64 = 0.75;
const MIN_VIDEO_KBPS: u32 = 500;
const NON_VIDEO_BPS: u64 = 500_000;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct Args {
    pub port: u16,
    pub web_root: PathBuf,
    /// `None` leaves redundancy to the transport's loss policy.
    pub force: Option<bool>,
    /// The signal, interleaved stereo. Read with the arguments, so that a file that isn't there ends
    /// the program before it has started anything.
    samples: Vec<f32>,
    bitrate: u32,
    frame_ms: u32,
    /// Samples per channel.
    lead: usize,
    video_cap: u32,
}

impl Args {
    /// `<port> <web root> <signal> <kb/s> <frame ms> <lead ms> [plain|red|auto [video kb/s]]`
    pub fn parse(args: &[String]) -> Result<Self, Error> {
        let (args, rest) = args.split_at(args.len().min(6));
        let [port, web_root, signal, kbps, frame_ms, lead_ms] = args else {
            return Err(
                "arguments: <port> <web root> <signal> <kb/s> <frame ms> <lead ms> \
                 [mode [video kb/s]]"
                    .into(),
            );
        };
        Ok(Self {
            port: port.parse()?,
            web_root: PathBuf::from(web_root),
            force: match rest.first().map_or("plain", String::as_str) {
                "plain" => Some(false),
                "red" => Some(true),
                "auto" => None,
                other => return Err(format!("unknown mode {other}").into()),
            },
            samples: std::fs::read(signal)
                .map_err(|e| format!("read {signal}: {e}"))?
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect(),
            bitrate: kbps.parse::<u32>()? * 1000,
            frame_ms: frame_ms.parse()?,
            lead: lead_ms.parse::<usize>()? * 48,
            video_cap: rest.get(1).map_or(Ok(0), |v| v.parse())?,
        })
    }

    /// The bandwidth ceiling the host would set for this video; `None` without any.
    pub fn max_bitrate(&self) -> Option<u64> {
        (self.video_cap > 0)
            .then(|| (f64::from(self.video_cap) * 1000.0 / BWE_HEADROOM) as u64 + NON_VIDEO_BPS)
    }
}

/// Sends the signal once a line arrives on stdin, and calls `ended` once stdin closes. Until then it
/// reports what the transport does on stdout.
pub async fn run(
    args: Args,
    transport: Transport,
    mut events: Events,
    ended: impl FnOnce() + Send + 'static,
) {
    let video = Arc::new(Video::default());
    let video_cap = args.video_cap;
    video.follow(TransportConfig::default().initial_bitrate_bps, video_cap);
    // Off while the lead goes out, whatever the mode.
    transport.force_audio_redundancy(Some(false));
    let redundant = Arc::new(AtomicBool::new(false));
    let force = args.force;
    std::thread::spawn({
        let (transport, redundant) = (transport.clone(), redundant.clone());
        move || {
            let mut line = String::new();
            let mut stdin = std::io::stdin().lock();
            if stdin.read_line(&mut line).unwrap_or(0) > 0 {
                if let Err(e) = send(&transport, &args, redundant) {
                    println!("FAILED {e}");
                }
                while stdin.read_line(&mut line).unwrap_or(0) > 0 {}
            }
            ended();
        }
    });

    let started = Instant::now();
    while let Some(ev) = events.recv().await {
        match ev {
            TransportEvent::Connected => {
                println!("CONNECTED");
                if video_cap > 0 {
                    let (video, transport) = (video.clone(), transport.clone());
                    std::thread::spawn(move || video.send(&transport));
                }
            }
            TransportEvent::TargetBitrate(bps) => video.follow(bps, video_cap),
            TransportEvent::KeyframeNeeded(_) => video.keyframe.store(true, Ordering::Relaxed),
            TransportEvent::Stats(s) => {
                // As the host does, which sizes the frames by it.
                if force.is_none() {
                    redundant.store(s.redundant_audio, Ordering::Relaxed);
                }
                println!(
                    "STATS t={:.1} loss={:?} bwe={:?} video_kbps={} rtt={:?} redundant={}",
                    started.elapsed().as_secs_f32(),
                    s.egress_loss,
                    s.bwe,
                    video.kbps.load(Ordering::Relaxed),
                    s.rtt,
                    s.redundant_audio
                );
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct Video {
    kbps: AtomicU32,
    keyframe: AtomicBool,
}

impl Video {
    fn follow(&self, bwe_bps: u64, cap: u32) {
        let kbps = (bwe_bps as f64 * BWE_HEADROOM / 1000.0) as u32;
        self.kbps.store(
            kbps.clamp(MIN_VIDEO_KBPS, cap.max(MIN_VIDEO_KBPS)),
            Ordering::Relaxed,
        );
    }

    fn send(&self, transport: &Transport) {
        let start = Instant::now();
        let mut seed = 1u32;
        for index in 0..=u64::MAX {
            let at = start + Duration::from_secs(1) * index as u32 / VIDEO_FPS;
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let len = (self.kbps.load(Ordering::Relaxed) * 1000 / 8 / VIDEO_FPS) as usize;
            // One AV1 frame OBU with its size, then noise.
            let mut data = vec![0x32];
            let mut left = len;
            while left >= 0x80 {
                data.push(left as u8 | 0x80);
                left >>= 7;
            }
            data.push(left as u8);
            data.extend((0..len).map(|_| {
                seed = seed.wrapping_mul(48_271);
                (seed >> 16) as u8
            }));
            let now = ws_proto::mono_now();
            transport.send_video(EncodedFrame {
                lane: 0,
                display: DisplayId(0),
                codec: VideoCodec::Av1,
                frame_index: index,
                keyframe: self.keyframe.swap(false, Ordering::Relaxed) || index == 0,
                recovers_from: None,
                capture_time: now,
                encode_start_time: now,
                encode_done_time: now,
                width: 1920,
                height: 1080,
                data: data.into(),
            });
        }
    }
}

/// Encodes and sends the signal in real time.
fn send(transport: &Transport, args: &Args, redundant: Arc<AtomicBool>) -> Result<(), Error> {
    let mut encoder = OpusFrameEncoder::new(128_000)?;
    encoder.follow_redundancy(redundant.clone());
    let dump = std::env::var_os(PACKETS_ENV);
    let mut dumped = Vec::new();
    let start = Instant::now();
    let (mut packets, mut largest) = (0, 0);
    for (i, block) in args.samples.chunks(BLOCK * 2).enumerate() {
        // Both frame lengths divide the lead, so no frame is half sent at the switch.
        if i * BLOCK == args.lead {
            encoder.set_bitrate(args.bitrate)?;
            encoder.set_frame_ms(args.frame_ms)?;
            transport.force_audio_redundancy(args.force);
            if let Some(on) = args.force {
                redundant.store(on, Ordering::Relaxed);
            }
        }
        let at = start + Duration::from_micros((i * BLOCK) as u64 * 1_000_000 / 48_000);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        encoder.push(block, at, |p| {
            if i * BLOCK >= args.lead {
                packets += 1;
                largest = largest.max(p.data.len());
            }
            if dump.is_some() {
                append(&mut dumped, &p);
            }
            transport.send_audio(p);
        })?;
    }
    // Only now, so that no file write holds up a packet.
    if let Some(path) = dump {
        std::fs::write(path, dumped)?;
    }
    println!("SENT packets={packets} largest={largest}");
    Ok(())
}

fn append(dumped: &mut Vec<u8>, packet: &AudioPacket) {
    dumped.extend(packet.capture_time.to_le_bytes());
    dumped.extend((packet.data.len() as u32).to_le_bytes());
    dumped.extend_from_slice(&packet.data);
}
