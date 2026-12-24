//! Game audio goes out twice (RFC 2198 RED) only to a receiver that answered with RED and only
//! while switched on, and never split across packets.

use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tokio::net::UdpSocket;
use ws_audio::encode::{MAX_PACKET_BYTES, MAX_REDUNDANT_FRAME_BYTES};
use ws_proto::{AudioDirection, AudioPacket};
use ws_transport::{Transport, TransportConfig};

/// The payload types str0m gives Opus and its RED wrapper.
const OPUS: u8 = 111;
const RED: u8 = 63;
/// Packets of silence ahead of a session's first audio.
const SILENT: usize = 1;

/// Sends one frame of each size, with redundancy overridden as given, to a peer that does or does
/// not accept RED. Returns the audio datagrams it got as (payload type, length), and the frame
/// sizes it decoded, without the silence a session starts with.
async fn run(peer_red: bool, frames: &[(Option<bool>, usize)]) -> (Vec<(u8, usize)>, Vec<usize>) {
    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    let offer = transport.offer().await.unwrap();
    assert!(offer.contains("a=rtpmap:63 red/48000/2"), "{offer}");
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = sock.local_addr().unwrap();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, peer_red)
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    let answer = rtc
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&offer).unwrap())
        .unwrap()
        .to_sdp_string();
    assert_eq!(answer.contains("red/48000"), peer_red, "{answer}");
    transport.accept_answer(answer).await.unwrap();

    let mut buf = vec![0u8; 2048];
    let mut datagrams = Vec::new();
    let mut received = Vec::new();
    let mut connected = false;
    let mut sent = 0;
    let mut next_send = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && received.len() < SILENT + frames.len() {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::Connected) => {
                    connected = true;
                    next_send = Instant::now() + Duration::from_millis(100);
                }
                Output::Event(Event::MediaData(d)) => received.push(d.data.len()),
                Output::Event(_) => {}
            }
        };
        if connected && sent < frames.len() && Instant::now() >= next_send {
            let (force, len) = frames[sent];
            transport.force_audio_redundancy(force);
            // The override and the audio travel on separate queues.
            tokio::time::sleep(Duration::from_millis(20)).await;
            transport.send_audio(AudioPacket {
                direction: AudioDirection::Playback,
                sequence: sent as u64,
                capture_time: ws_proto::mono_now(),
                sample_rate: 48_000,
                channels: 2,
                data: Bytes::from(vec![0xfc; len]),
            });
            sent += 1;
            next_send += Duration::from_millis(100);
        }
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(5));
        let input = match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, source))) => {
                // The RTP header is not encrypted: version 2, then marker and payload type.
                if n > 12 && buf[0] & 0xc0 == 0x80 && [OPUS, RED].contains(&(buf[1] & 0x7f)) {
                    datagrams.push((buf[1] & 0x7f, n));
                }
                Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: buf[..n].try_into().unwrap(),
                    },
                )
            }
            _ => Input::Timeout(Instant::now()),
        };
        rtc.handle_input(input).unwrap();
    }
    assert!(connected, "the peer never connected");
    assert_eq!(received[..SILENT], [3; SILENT]);
    (datagrams.split_off(SILENT), received.split_off(SILENT))
}

/// RTP header, extensions and SRTP tag come to less than this.
const OVERHEAD: usize = 60;

#[tokio::test]
async fn redundancy_switches_per_frame_and_both_copies_share_one_packet() {
    let small = MAX_REDUNDANT_FRAME_BYTES;
    let frames = [
        (None, 300),
        (Some(true), 301),
        (Some(true), 302),
        (Some(true), small),
        (Some(true), small),
        // Too large to double: it goes out whole, once.
        (Some(true), MAX_PACKET_BYTES - 1),
        (Some(true), MAX_PACKET_BYTES),
        (Some(false), 303),
    ];
    let (datagrams, received) = run(true, &frames).await;

    let sizes: Vec<usize> = frames.iter().map(|f| f.1).collect();
    assert_eq!(received, sizes);
    let types: Vec<u8> = datagrams.iter().map(|d| d.0).collect();
    assert_eq!(
        types,
        [OPUS, RED, RED, RED, RED, RED, OPUS, OPUS],
        "{datagrams:?}"
    );
    // What each datagram carries: the frame, and under RED the one before when they both fit.
    let carried = [
        300,
        301,
        301 + 302,
        302 + small,
        small + small,
        MAX_PACKET_BYTES - 1,
        MAX_PACKET_BYTES,
        303,
    ];
    for (i, (&(_, len), carried)) in datagrams.iter().zip(carried).enumerate() {
        assert!(
            (carried..carried + OVERHEAD).contains(&len),
            "frame {i}: {len} bytes for {carried}"
        );
    }
}

#[tokio::test]
async fn a_receiver_without_red_gets_plain_opus() {
    let frames = [(Some(true), 300), (Some(true), 300), (None, 300)];
    let (datagrams, received) = run(false, &frames).await;
    assert_eq!(received, [300, 300, 300]);
    for (pt, len) in datagrams {
        assert_eq!(pt, OPUS);
        assert!(len < 300 + OVERHEAD, "{len} bytes");
    }
}
