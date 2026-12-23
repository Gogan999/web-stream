//! The game audio path on its own, for measuring what a browser gets out of it: the host's Opus
//! encoder and transport, behind the embedded signaling server, sending a signal from a file
//! instead of captured audio. Driven by `web/test/lib/audio.js`.
//!
//! `audio_path <port> <web root> <signal> <kb/s> <frame ms> <lead ms> [plain|red|auto [video kb/s]]`.
//! With `red` every packet after the lead carries the frame before it too; `auto` leaves that to the
//! transport's own loss policy, as the host does. It listens for media on UDP port `<port>`.
//!
//! Audio alone says nothing about the bandwidth estimate, which then only reaches what was sent.
//! `video kb/s`, the host's video bitrate setting, adds a second stream that follows the estimate as
//! the host's encoder does. It is noise in AV1 framing: it loads the link but does not decode.
//!
//! The signal is interleaved stereo f32le at 48 kHz. Its first `lead ms` go out at 128 kb/s in
//! 10 ms frames whatever is being measured, so the receiver can always line up with it. Sending
//! starts when a line arrives on stdin, and the program ends when stdin closes.

use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ws_audio::encode::OpusFrameEncoder;
use ws_proto::{ClientSignal, DisplayId, EncodedFrame, HostSignal, VideoCodec};
use ws_signaling::{Notice, SessionEvent, SignalingConfig, SignalingServer, SignalingSession};
use ws_transport::{Transport, TransportConfig, TransportEvent};

/// Samples per channel handed to the encoder at a time, as a capture device would.
const BLOCK: usize = 480;
const VIDEO_FPS: u32 = 60;
/// As the host has it (media.rs): the share of the estimate the encoder is given, its floor, and the
/// room left above the video for everything else.
const BWE_HEADROOM: f64 = 0.75;
const MIN_VIDEO_KBPS: u32 = 500;
const NON_VIDEO_BPS: u64 = 500_000;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (args, rest) = args.split_at(args.len().min(6));
    let [port, web_root, signal, kbps, frame_ms, lead_ms] = args else {
        return Err(
            "usage: audio_path <port> <web root> <signal> <kb/s> <frame ms> <lead ms> \
                    [mode [video kb/s]]"
                .into(),
        );
    };
    let mode = rest.first().map_or("plain", String::as_str);
    let video_cap: u32 = rest.get(1).map_or(Ok(0), |v| v.parse())?;
    let force = match mode {
        "plain" => Some(false),
        "red" => Some(true),
        "auto" => None,
        other => return Err(format!("unknown mode {other}").into()),
    };
    let port: u16 = port.parse()?;
    let bitrate = kbps.parse::<u32>()? * 1000;
    let frame_ms: u32 = frame_ms.parse()?;
    let lead = lead_ms.parse::<usize>()? * 48;
    let samples: Vec<f32> = std::fs::read(signal)?
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();

    let data_dir = std::env::temp_dir().join(format!("ws-audio-path-{}", std::process::id()));
    let mut config = SignalingConfig::new(([127, 0, 0, 1], port).into(), data_dir.clone());
    config.web_root = Some(PathBuf::from(web_root));
    let (server, mut events) = SignalingServer::new(config)?;
    server
        .handle()
        .open_pairing_for(Duration::from_secs(600))
        .await?;
    tokio::spawn(server.serve());

    let (transport, mut transport_events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: port,
        tcp_port: None,
        max_bitrate_bps: match video_cap {
            0 => TransportConfig::default().max_bitrate_bps,
            cap => (f64::from(cap) * 1000.0 / BWE_HEADROOM) as u64 + NON_VIDEO_BPS,
        },
        ..Default::default()
    })
    .await?;
    let video = Arc::new(Video::default());
    let start_bps = ws_transport::start_bps(TransportConfig::default().initial_bitrate_bps);
    video.follow(start_bps, video_cap);

    tokio::spawn(async move {
        while let Some(n) = events.notices.recv().await {
            if let Notice::PairingCode { code, .. } = n {
                println!("PAIRING_CODE {code}");
            }
        }
    });
    // Off while the lead goes out, whatever the mode.
    transport.force_audio_redundancy(Some(false));
    let redundant = Arc::new(AtomicBool::new(false));
    tokio::spawn({
        let redundant = redundant.clone();
        let video = video.clone();
        let transport = transport.clone();
        async move {
            let started = Instant::now();
            while let Some(ev) = transport_events.recv().await {
                match ev {
                    TransportEvent::Connected => {
                        println!("CONNECTED");
                        if video_cap > 0 {
                            let (video, transport) = (video.clone(), transport.clone());
                            std::thread::spawn(move || video.send(&transport));
                        }
                    }
                    TransportEvent::TargetBitrate(bps) => video.follow(bps, video_cap),
                    TransportEvent::KeyframeNeeded(_) => {
                        video.keyframe.store(true, Ordering::Relaxed)
                    }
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
    });
    std::thread::spawn({
        let transport = transport.clone();
        move || {
            let mut line = String::new();
            let mut stdin = std::io::stdin().lock();
            if stdin.read_line(&mut line).unwrap_or(0) > 0 {
                if let Err(e) = send(
                    &transport, &samples, bitrate, frame_ms, lead, force, redundant,
                ) {
                    println!("FAILED {e}");
                }
                while stdin.read_line(&mut line).unwrap_or(0) > 0 {}
            }
            // The signaling server's certificate and pairing are only good for this run.
            if let Err(e) = std::fs::remove_dir_all(&data_dir) {
                println!("FAILED to remove {}: {e}", data_dir.display());
            }
            std::process::exit(0);
        }
    });

    println!("LISTENING https://127.0.0.1:{port}");
    while let Some(session) = events.sessions.recv().await {
        tokio::spawn(run_session(session, transport.clone()));
    }
    Ok(())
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
fn send(
    transport: &Transport,
    samples: &[f32],
    bitrate: u32,
    frame_ms: u32,
    lead: usize,
    force: Option<bool>,
    redundant: Arc<AtomicBool>,
) -> Result<(), ws_audio::AudioError> {
    let mut encoder = OpusFrameEncoder::new(128_000)?;
    encoder.follow_redundancy(redundant.clone());
    let start = Instant::now();
    let (mut packets, mut largest) = (0, 0);
    for (i, block) in samples.chunks(BLOCK * 2).enumerate() {
        // Both frame lengths divide the lead, so no frame is half sent at the switch.
        if i * BLOCK == lead {
            encoder.set_bitrate(bitrate)?;
            encoder.set_frame_ms(frame_ms)?;
            transport.force_audio_redundancy(force);
            if let Some(on) = force {
                redundant.store(on, Ordering::Relaxed);
            }
        }
        let at = start + Duration::from_micros((i * BLOCK) as u64 * 1_000_000 / 48_000);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        encoder.push(block, at, |p| {
            if i * BLOCK >= lead {
                packets += 1;
                largest = largest.max(p.data.len());
            }
            transport.send_audio(p);
        })?;
    }
    println!("SENT packets={packets} largest={largest}");
    Ok(())
}

async fn run_session(mut session: SignalingSession, transport: Transport) {
    let mut send_offer = true;
    loop {
        if send_offer {
            send_offer = false;
            match transport.offer().await {
                Ok(sdp) => {
                    if !session.send(HostSignal::Offer { sdp }).await {
                        break;
                    }
                }
                Err(e) => println!("FAILED offer: {e}"),
            }
        }
        match session.recv().await {
            Some(SessionEvent::Signal(ClientSignal::Answer { sdp })) => {
                if let Err(e) = transport.accept_answer(sdp).await {
                    println!("FAILED answer: {e}");
                }
            }
            Some(SessionEvent::Signal(ClientSignal::Candidate { candidate, .. })) => {
                transport.add_remote_candidate(candidate)
            }
            Some(SessionEvent::Signal(ClientSignal::Restart)) => send_offer = true,
            Some(SessionEvent::Signal(ClientSignal::Handoff) | SessionEvent::HandedOff) => {}
            Some(SessionEvent::Ended(_)) | None => break,
        }
    }
    transport.close();
}
