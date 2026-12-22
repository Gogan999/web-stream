//! The game audio path on its own, for measuring what a browser gets out of it: the host's Opus
//! encoder and transport, behind the embedded signaling server, sending a signal from a file
//! instead of captured audio. Driven by `web/test/lib/audio.js`.
//!
//! `audio_path <port> <web root> <signal> <kb/s> <frame ms> <lead ms>`. The signal is interleaved
//! stereo f32le at 48 kHz. Its first `lead ms` go out at 128 kb/s in 10 ms frames whatever is being
//! measured, so the receiver can always line up with it. Sending starts when a line arrives on
//! stdin.

use std::io::BufRead;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ws_audio::encode::OpusFrameEncoder;
use ws_proto::{ClientSignal, HostSignal};
use ws_signaling::{Notice, SessionEvent, SignalingConfig, SignalingServer, SignalingSession};
use ws_transport::{Transport, TransportConfig, TransportEvent};

/// Samples per channel handed to the encoder at a time, as a capture device would.
const BLOCK: usize = 480;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [port, web_root, signal, kbps, frame_ms, lead_ms] = args.as_slice() else {
        return Err(
            "usage: audio_path <port> <web root> <signal> <kb/s> <frame ms> <lead ms>".into(),
        );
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
    let mut config = SignalingConfig::new(([127, 0, 0, 1], port).into(), data_dir);
    config.web_root = Some(PathBuf::from(web_root));
    let (server, mut events) = SignalingServer::new(config)?;
    server
        .handle()
        .open_pairing_for(Duration::from_secs(600))
        .await?;
    tokio::spawn(server.serve());

    let (transport, mut transport_events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await?;

    tokio::spawn(async move {
        while let Some(n) = events.notices.recv().await {
            if let Notice::PairingCode { code, .. } = n {
                println!("PAIRING_CODE {code}");
            }
        }
    });
    tokio::spawn(async move {
        while let Some(ev) = transport_events.recv().await {
            if ev == TransportEvent::Connected {
                println!("CONNECTED");
            }
        }
    });
    std::thread::spawn({
        let transport = transport.clone();
        move || {
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) > 0 {
                if let Err(e) = send(&transport, &samples, bitrate, frame_ms, lead) {
                    println!("FAILED {e}");
                }
            }
        }
    });

    println!("LISTENING https://127.0.0.1:{port}");
    while let Some(session) = events.sessions.recv().await {
        tokio::spawn(run_session(session, transport.clone()));
    }
    Ok(())
}

/// Encodes and sends the signal in real time.
fn send(
    transport: &Transport,
    samples: &[f32],
    bitrate: u32,
    frame_ms: u32,
    lead: usize,
) -> Result<(), ws_audio::AudioError> {
    let mut encoder = OpusFrameEncoder::new(128_000)?;
    let start = Instant::now();
    let (mut packets, mut largest) = (0, 0);
    for (i, block) in samples.chunks(BLOCK * 2).enumerate() {
        // Both frame lengths divide the lead, so no frame is half sent at the switch.
        if i * BLOCK == lead {
            encoder.set_bitrate(bitrate)?;
            encoder.set_frame_ms(frame_ms)?;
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
