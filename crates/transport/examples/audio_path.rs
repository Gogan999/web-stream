//! The game audio path on its own, for measuring what a browser gets out of it: the host's Opus
//! encoder and transport, behind the embedded signaling server, sending a signal from a file
//! instead of captured audio. Driven by `web/test/lib/audio.js`.
//!
//! `audio_path <port> <web root> <signal> <kb/s> <frame ms> <lead ms> [plain|red|auto|toggle:<ms>
//! [video kb/s [ceiling b/s [still ms [ppm:<n>]]]]]`.
//! With `red` every packet after the lead carries the frame before it too; `toggle` starts without
//! and changes over every so many ms after the lead; `auto` leaves it to the transport's own loss
//! policy, as the host does. It listens for media on UDP port `<port>`.
//!
//! Audio alone says nothing about the bandwidth estimate, which then only reaches what was sent.
//! `video kb/s`, the host's video bitrate setting, adds a second stream that follows the estimate as
//! the host's encoder does. It is noise in AV1 framing: it loads the link but does not decode. For
//! the first `still ms` after sending starts its frames are tiny, as for a picture that stands still.
//!
//! `ceiling b/s` is what the estimate is probed up to. Without it, or with 0, that is what the host
//! would set for the video, and the transport's default without any: far more than the host asks for.
//!
//! `ppm:<n>` has the signal come from a sound card whose clock is that many parts per million fast,
//! or slow if below zero.
//!
//! The signal is interleaved stereo f32le at 48 kHz. Its first `lead ms` go out at 128 kb/s in
//! 10 ms frames whatever is being measured, so the receiver can always line up with it. Sending
//! starts when a line arrives on stdin, and the program ends when stdin closes. `WS_AUDIO_PACKETS`
//! names a file for the packets as encoded (`support/audio_source.rs`).

#[path = "support/audio_source.rs"]
mod audio_source;

use std::time::Duration;

use audio_source::Args;
// What pace.rs in `audio_source` looks for here.
use ws_audio::{Result, convert, encode};
use ws_proto::{ClientSignal, HostSignal};
use ws_signaling::{Notice, SessionEvent, SignalingConfig, SignalingServer, SignalingSession};
use ws_transport::{Transport, TransportConfig};

#[tokio::main]
async fn main() -> std::result::Result<(), audio_source::Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = Args::parse(&args)?;
    if args.device.is_some() {
        return Err("only split-audio captures".into());
    }
    let port = args.port;

    let data_dir = std::env::temp_dir().join(format!("ws-audio-path-{}", std::process::id()));
    let mut config = SignalingConfig::new(([127, 0, 0, 1], port).into(), data_dir.clone());
    config.web_root = Some(args.web_root.clone());
    let (server, mut events) = SignalingServer::new(config)?;
    server
        .handle()
        .open_pairing_for(Duration::from_secs(600))
        .await?;
    tokio::spawn(server.serve());

    let (transport, transport_events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: port,
        tcp_port: None,
        max_bitrate_bps: args
            .max_bitrate()
            .unwrap_or(TransportConfig::default().max_bitrate_bps),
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
    tokio::spawn(audio_source::run(
        args,
        transport.clone(),
        transport_events,
        audio_source::send,
        move || {
            // The signaling server's certificate and pairing are only good for this run.
            if let Err(e) = std::fs::remove_dir_all(&data_dir) {
                println!("FAILED to remove {}: {e}", data_dir.display());
            }
            std::process::exit(0);
        },
    ));

    println!("LISTENING https://127.0.0.1:{port}");
    while let Some(session) = events.sessions.recv().await {
        tokio::spawn(run_session(session, transport.clone()));
    }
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
