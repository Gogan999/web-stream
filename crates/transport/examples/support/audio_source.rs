//! What `audio_path.rs` and the host's `split-audio.rs` send, and how they are driven, in one place
//! so that a difference between their results comes from the path and not from the source.

use std::ffi::OsString;
use std::io::BufRead;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ws_audio::encode::OpusFrameEncoder;
use ws_proto::{AudioPacket, DisplayId, EncodedFrame, VideoCodec};
use ws_transport::{Events, Transport, TransportConfig, TransportEvent};

// What the host's capture paces its encoder with, which the crate keeps to itself. It is written for
// that crate's root: whoever includes this file has `convert`, `encode` and `Result` in its own.
#[path = "../../../audio/src/pace.rs"]
#[allow(dead_code)]
mod pace;
use pace::Pace;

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
/// A frame of a still picture, in bytes.
const STILL_FRAME: usize = 200;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct Args {
    pub port: u16,
    pub web_root: PathBuf,
    /// `None` leaves redundancy to the transport's loss policy.
    pub force: Option<bool>,
    /// The output device to play the signal into and capture it from. `None` encodes it as it is.
    pub device: Option<String>,
    /// The signal, interleaved stereo. Read with the arguments, so that a file that isn't there ends
    /// the program before it has started anything.
    pub samples: Vec<f32>,
    pub bitrate: u32,
    pub frame_ms: u32,
    /// Samples per channel.
    pub lead: usize,
    /// `force` turns to its opposite each time this many samples per channel have gone by.
    toggle: Option<usize>,
    /// How much faster than the PC's clock the sample clock runs, in parts per million.
    ppm: f64,
    video_cap: u32,
    ceiling_bps: Option<u64>,
    /// How long after sending starts the video is a still picture.
    still: Duration,
}

impl Args {
    /// `<port> <web root> <signal> <kb/s> <frame ms> <lead ms>
    /// [plain|red|auto|toggle:<ms> [video kb/s [ceiling b/s [still ms [ppm:<n>|capture:<device>]]]]]`
    pub fn parse(args: &[String]) -> Result<Self, Error> {
        let (args, rest) = args.split_at(args.len().min(6));
        let [port, web_root, signal, kbps, frame_ms, lead_ms] = args else {
            return Err(
                "arguments: <port> <web root> <signal> <kb/s> <frame ms> <lead ms> \
                 [mode [video kb/s [ceiling b/s [still ms [source]]]]]"
                    .into(),
            );
        };
        let ceiling_bps: u64 = rest.get(2).map_or(Ok(0), |v| v.parse())?;
        let still_ms: u64 = rest.get(3).map_or(Ok(0), |v| v.parse())?;
        let mode = rest.first().map_or("plain", String::as_str);
        let toggle_ms = match mode.strip_prefix("toggle:") {
            Some(ms) => Some(ms.parse::<NonZeroUsize>()?.get()),
            None => None,
        };
        let source = rest.get(4).map_or("ppm:0", String::as_str);
        let (ppm, device) = match source.split_once(':') {
            Some(("ppm", ppm)) => (ppm.parse::<f64>()?, None),
            Some(("capture", device)) => (0.0, Some(device.to_string())),
            _ => return Err(format!("unknown source {source}").into()),
        };
        Ok(Self {
            port: port.parse()?,
            web_root: PathBuf::from(web_root),
            force: match mode {
                "plain" => Some(false),
                "red" => Some(true),
                "auto" => None,
                _ if toggle_ms.is_some() => Some(false),
                other => return Err(format!("unknown mode {other}").into()),
            },
            toggle: toggle_ms.map(|ms| ms * 48),
            device,
            ppm,
            samples: std::fs::read(signal)
                .map_err(|e| format!("read {signal}: {e}"))?
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect(),
            bitrate: kbps.parse::<u32>()? * 1000,
            frame_ms: frame_ms.parse()?,
            lead: lead_ms.parse::<usize>()? * 48,
            video_cap: rest.get(1).map_or(Ok(0), |v| v.parse())?,
            ceiling_bps: (ceiling_bps > 0).then_some(ceiling_bps),
            still: Duration::from_millis(still_ms),
        })
    }

    /// The bandwidth ceiling: the one asked for (0 asks for none), or what the host would set for this
    /// video. `None` without either.
    pub fn max_bitrate(&self) -> Option<u64> {
        self.ceiling_bps.or_else(|| {
            (self.video_cap > 0)
                .then(|| (f64::from(self.video_cap) * 1000.0 / BWE_HEADROOM) as u64 + NON_VIDEO_BPS)
        })
    }
}

/// What went out: the numbers of the closing line, and the packets if [`PACKETS_ENV`] asks for them.
pub struct Sent {
    packets: u32,
    largest: usize,
    path: Option<OsString>,
    dumped: Vec<u8>,
}

impl Sent {
    pub fn new(args: &Args) -> Self {
        let path = std::env::var_os(PACKETS_ENV);
        // Room for all of it with some to spare: to grow what is tens of megabytes after ten minutes
        // is to copy it, and holds up a packet.
        let a_second = args.bitrate.max(128_000) as usize / 8 * 5 / 4 + 100 * 12;
        let room = (args.samples.len() / 2 / 48_000 + 1) * a_second;
        Self {
            packets: 0,
            largest: 0,
            dumped: Vec::with_capacity(if path.is_some() { room } else { 0 }),
            path,
        }
    }

    /// Takes note of `packet`; `lead` says that it belongs to the lead, which does not count.
    pub fn add(&mut self, packet: &AudioPacket, lead: bool) {
        if !lead {
            self.packets += 1;
            self.largest = self.largest.max(packet.data.len());
        }
        if self.path.is_some() {
            self.dumped.extend(packet.capture_time.to_le_bytes());
            let len = packet.data.len() as u32;
            self.dumped.extend(len.to_le_bytes());
            self.dumped.extend_from_slice(&packet.data);
        }
    }

    /// Only once everything is sent, so that no file write holds up a packet.
    pub fn finish(self) -> Result<(), Error> {
        if let Some(path) = self.path {
            std::fs::write(path, self.dumped)?;
        }
        println!("SENT packets={} largest={}", self.packets, self.largest);
        Ok(())
    }
}

/// Has `send` send the signal once a line arrives on stdin, and calls `ended` once stdin closes.
/// Until then it reports what the transport does on stdout. `send` is given the flag that is set
/// while audio goes out twice.
pub async fn run(
    args: Args,
    transport: Transport,
    mut events: Events,
    send: impl FnOnce(&Transport, &Args, Arc<AtomicBool>) -> Result<(), Error> + Send + 'static,
    ended: impl FnOnce() + Send + 'static,
) {
    // Said back, as a build that does not know the argument would run without it.
    match args.max_bitrate() {
        Some(bps) => println!("CEILING {bps}"),
        None => println!("CEILING default"),
    }
    match &args.device {
        Some(device) => println!("SOURCE capture:{device}"),
        None => println!("SOURCE ppm:{}", args.ppm),
    }
    let video = Arc::new(Video {
        still: args.still,
        ..Default::default()
    });
    let video_cap = args.video_cap;
    video.follow(TransportConfig::default().initial_bitrate_bps, video_cap);
    // Off while the lead goes out, whatever the mode.
    transport.force_audio_redundancy(Some(false));
    let redundant = Arc::new(AtomicBool::new(false));
    let force = args.force;
    let started = Instant::now();
    std::thread::spawn({
        let (transport, redundant) = (transport.clone(), redundant.clone());
        let video = video.clone();
        move || {
            let mut line = String::new();
            let mut stdin = std::io::stdin().lock();
            if stdin.read_line(&mut line).unwrap_or(0) > 0 {
                println!("PLAY t={:.2}", started.elapsed().as_secs_f32());
                let _ = video.playing.set(Instant::now());
                if let Err(e) = send(&transport, &args, redundant) {
                    println!("FAILED {e}");
                }
                while stdin.read_line(&mut line).unwrap_or(0) > 0 {}
            }
            ended();
        }
    });

    while let Some(ev) = events.recv().await {
        match ev {
            TransportEvent::Connected => {
                println!("CONNECTED");
                if video_cap > 0 {
                    let (video, transport) = (video.clone(), transport.clone());
                    std::thread::spawn(move || video.send(&transport));
                }
            }
            TransportEvent::TargetBitrate(bps) => {
                video.follow(bps, video_cap);
                println!("TARGET t={:.2} bps={bps}", started.elapsed().as_secs_f32());
            }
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
    /// When the signal started.
    playing: OnceLock<Instant>,
    still: Duration,
}

impl Video {
    fn follow(&self, bwe_bps: u64, cap: u32) {
        let kbps = (bwe_bps as f64 * BWE_HEADROOM / 1000.0) as u32;
        self.kbps.store(
            kbps.clamp(MIN_VIDEO_KBPS, cap.max(MIN_VIDEO_KBPS)),
            Ordering::Relaxed,
        );
    }

    fn is_still(&self) -> bool {
        !self.still.is_zero() && self.playing.get().is_none_or(|t| t.elapsed() < self.still)
    }

    fn send(&self, transport: &Transport) {
        let start = Instant::now();
        let mut seed = 1u32;
        for index in 0..=u64::MAX {
            let at = start + Duration::from_secs(1) * index as u32 / VIDEO_FPS;
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let len = if self.is_still() {
                STILL_FRAME
            } else {
                (self.kbps.load(Ordering::Relaxed) * 1000 / 8 / VIDEO_FPS) as usize
            };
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

/// Encodes and sends the signal in real time, as the host does what a sound card gives it.
///
/// A card has a clock of its own. The capture sees it only in when buffers come: `ppm` too fast and
/// 480 samples are there every 10 ms less a little. The time it gives a buffer is the PC's (now, less
/// what is waiting), and the encoder uses that for the first packet alone. From there on
/// `capture_time`, and with it the RTP timestamp, counts samples, so it runs as the card does. It
/// comes back to the PC's clock in two ways: [`Pace`] leaves out or adds silence in a pause, and the
/// encoder jumps once a slow card has fallen 80 ms behind. Here only the times of the buffers are
/// made up; everything after them is the host's own code. A card that is not off gives exactly one
/// block every 10 ms, and then `Pace` has nothing to do.
pub fn send(transport: &Transport, args: &Args, redundant: Arc<AtomicBool>) -> Result<(), Error> {
    let mut encoder = OpusFrameEncoder::new(128_000)?;
    encoder.follow_redundancy(redundant.clone());
    let mut sent = Sent::new(args);
    let rate = 48_000.0 * (1.0 + args.ppm / 1e6);
    let start = Instant::now();
    let mut pace = Pace::new(start);
    let mut forced = args.force;
    for (i, block) in args.samples.chunks(BLOCK * 2).enumerate() {
        let first = i * BLOCK;
        // Both frame lengths divide the lead, so no frame is half sent at the switch.
        if first == args.lead {
            encoder.set_bitrate(args.bitrate)?;
            encoder.set_frame_ms(args.frame_ms)?;
        }
        if first >= args.lead {
            let wanted = args.force.map(|on| {
                let turns = args.toggle.map_or(0, |every| (first - args.lead) / every);
                on ^ (turns % 2 == 1)
            });
            if first == args.lead || wanted != forced {
                transport.force_audio_redundancy(wanted);
                if let Some(on) = wanted {
                    redundant.store(on, Ordering::Relaxed);
                }
                forced = wanted;
            }
        }
        let at = start + Duration::from_secs_f64(first as f64 / rate);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        let mut emit = |p: AudioPacket| {
            sent.add(&p, first < args.lead);
            transport.send_audio(p);
        };
        pace.push(&mut encoder, block, at, Instant::now(), &mut emit)?;
    }
    sent.finish()
}
