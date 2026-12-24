//! The largest frame the audio encoder makes reaches a peer as one RTP packet: Opus has no
//! fragmentation, so a browser cannot put a split one back together. And each session's audio starts
//! with a packet of silence.

use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use ws_audio::encode::{DATAGRAM_MTU, MAX_PACKET_BYTES};
use ws_proto::{AudioDirection, AudioPacket, SILENT_OPUS};
use ws_transport::{Transport, TransportConfig};

/// The payload type str0m gives Opus.
const OPUS_PT: u8 = 111;

#[tokio::test]
async fn a_maximum_size_audio_frame_is_one_packet() {
    assert_eq!(
        DATAGRAM_MTU,
        RtcConfig::default().mtu(),
        "the cap follows str0m's MTU, which the transport leaves alone"
    );

    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    // The second session is a browser that connects again.
    for _ in 0..2 {
        a_session(&transport).await;
    }
}

async fn a_session(transport: &Transport) {
    let offer = transport.offer().await.unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = sock.local_addr().unwrap();
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    let answer = rtc
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&offer).unwrap())
        .unwrap();
    transport
        .accept_answer(answer.to_sdp_string())
        .await
        .unwrap();

    // One byte more than the cap goes out too, to show the cap is no smaller than it has to be.
    let sizes = [MAX_PACKET_BYTES, MAX_PACKET_BYTES + 1];
    let mut buf = vec![0u8; 2048];
    let mut received = Vec::new();
    let mut times = Vec::new();
    let mut datagrams = Vec::new();
    let mut connected = false;
    let mut sent = 0;
    let mut next_send = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && received.len() < 4 {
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
                Output::Event(Event::MediaData(d)) => {
                    received.push(d.data.to_vec());
                    times.push(d.time.numer());
                }
                Output::Event(_) => {}
            }
        };
        if connected && sent < sizes.len() && Instant::now() >= next_send {
            transport.send_audio(AudioPacket {
                direction: AudioDirection::Playback,
                sequence: sent as u64,
                capture_time: ws_proto::mono_now(),
                sample_rate: 48_000,
                channels: 2,
                data: Bytes::from(vec![0xfc; sizes[sent]]),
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
                if n > 12 && buf[0] & 0xc0 == 0x80 && buf[1] & 0x7f == OPUS_PT {
                    datagrams.push(n);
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
    // For the browser's buffer, 10 ms ahead of the first frame.
    assert_eq!(received[0], SILENT_OPUS);
    assert_eq!(times[1] - times[0], 480);
    let sizes: Vec<_> = received[1..].iter().map(Vec::len).collect();
    assert_eq!(sizes, [MAX_PACKET_BYTES, MAX_PACKET_BYTES, 1]);
    let overhead = datagrams[1] - MAX_PACKET_BYTES;
    println!(
        "datagram {} bytes: {overhead} of RTP header, extensions and SRTP tag",
        datagrams[1]
    );
    // Headers come on top of the payload limit; the datagram must still be far inside 1280.
    assert!(datagrams[1] <= 1232, "{} bytes", datagrams[1]);
}
