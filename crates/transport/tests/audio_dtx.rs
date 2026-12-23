//! Opus DTX leaves gaps in the audio stream (GOAL-50 lever E9): in silence the encoder sends the
//! first 1-byte DTX packet, then nothing until a comfort-noise refresh up to 400 ms later. This
//! checks the RTP side of such a stream while RED (RFC 2198) is on, since that is where a gap could
//! go wrong: the timestamp has to jump by the samples left out while the sequence numbers stay
//! consecutive (RFC 7587), and the redundant copy in each packet has to be the packet sent just
//! before it. str0m keeps RED history per packet written, so after a gap the copy is the gap's
//! last packet (often the 1-byte DTX one), never anything older; and it drops a copy whose
//! timestamp offset does not fit RED's 14 bits (16383 samples, about 341 ms at 48 kHz), so after
//! a 400 ms gap the first packet goes out with no copy at all rather than a malformed one.

use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RawPacket, RedDecoder};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tokio::net::UdpSocket;
use ws_proto::{AudioDirection, AudioPacket};
use ws_transport::{Transport, TransportConfig};

/// The payload types str0m gives Opus and its RED wrapper.
const OPUS: u8 = 111;
const RED: u8 = 63;
/// Samples per 10 ms frame at 48 kHz.
const FRAME: u32 = 480;
/// The largest timestamp offset a RED block header can carry.
const MAX_RED_OFFSET: u32 = 0x3fff;

/// One packet the encoder sends: its 10 ms frame index on the sample clock, and its payload.
/// Frames between two entries are the ones DTX left out.
fn dtx_stream() -> Vec<(u32, Vec<u8>)> {
    // A full frame, tagged with its index so a redundant copy can be traced back to it.
    let tone = |k: u32| (k, vec![k as u8; 200]);
    // What libopus returns for a frame it leaves out under DTX: the TOC byte alone.
    let dtx = |k: u32| (k, vec![0xfc]);
    vec![
        tone(0),
        tone(1),
        tone(2),
        dtx(3),
        // A 200 ms gap, then sound: its copy is the DTX packet, 20 frames back.
        tone(23),
        tone(24),
        dtx(25),
        // A 400 ms gap: 40 frames is 19200 samples, too far back for a RED offset.
        tone(65),
        tone(66),
    ]
}

/// RTP header, decrypted payload of each audio packet the peer got.
async fn run(stream: &[(u32, Vec<u8>)]) -> Vec<(str0m::rtp::RtpHeader, Vec<u8>)> {
    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    // Every packet goes out under RED, whatever the loss.
    transport.force_audio_redundancy(Some(true));
    let offer = transport.offer().await.unwrap();
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = sock.local_addr().unwrap();
    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_h264(true)
        .enable_opus(true, true)
        .enable_raw_packets(true)
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    let answer = rtc
        .sdp_api()
        .accept_offer(SdpOffer::from_sdp_string(&offer).unwrap())
        .unwrap()
        .to_sdp_string();
    assert!(answer.contains("red/48000"), "{answer}");
    transport.accept_answer(answer).await.unwrap();

    let mut buf = vec![0u8; 2048];
    let mut packets = Vec::new();
    let mut connected = false;
    let mut sent = 0;
    // Capture time of frame 0, once connected. Frames go out when the wall clock reaches their
    // capture time, as the encoder would send them.
    let mut base = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && packets.len() < stream.len() {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::Connected) => {
                    connected = true;
                    base = Some(ws_proto::mono_now() + 100_000);
                }
                Output::Event(Event::RawPacket(raw)) => {
                    if let RawPacket::RtpRx(header, payload) = *raw
                        && [OPUS, RED].contains(&*header.payload_type)
                    {
                        packets.push((header, payload));
                    }
                }
                Output::Event(_) => {}
            }
        };
        if let Some(base) = base
            && sent < stream.len()
        {
            let (k, data) = &stream[sent];
            let capture_time = base + u64::from(*k) * 10_000;
            if ws_proto::mono_now() >= capture_time {
                transport.send_audio(AudioPacket {
                    direction: AudioDirection::Playback,
                    sequence: sent as u64,
                    capture_time,
                    sample_rate: 48_000,
                    channels: 2,
                    data: Bytes::from(data.clone()),
                });
                sent += 1;
            }
        }
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(5));
        let input = match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, source))) => Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source,
                    destination: local,
                    contents: buf[..n].try_into().unwrap(),
                },
            ),
            _ => Input::Timeout(Instant::now()),
        };
        rtc.handle_input(input).unwrap();
    }
    assert!(connected, "the peer never connected");
    packets
}

#[tokio::test]
async fn a_dtx_gap_under_red_jumps_the_timestamp_and_never_resends_stale_frames() {
    let stream = dtx_stream();
    let packets = run(&stream).await;
    assert_eq!(packets.len(), stream.len(), "every packet arrived");

    let (first, _) = &packets[0];
    for (i, ((header, payload), (k, data))) in packets.iter().zip(&stream).enumerate() {
        assert_eq!(*header.payload_type, RED, "packet {i} went out under RED");
        // Consecutive sequence numbers: a gap is not loss.
        assert_eq!(
            header.sequence_number,
            first.sequence_number.wrapping_add(i as u16),
            "packet {i}"
        );
        // The timestamp follows the capture time, so it jumps over the frames DTX left out.
        assert_eq!(
            header.timestamp.wrapping_sub(first.timestamp),
            k * FRAME,
            "packet {i} (frame {k})"
        );

        let blocks = RedDecoder::decode(payload).unwrap();
        let (primary, redundant) = blocks.split_last().unwrap();
        assert!(primary.is_primary);
        assert_eq!(primary.pt, OPUS);
        assert_eq!(
            primary.payload,
            &data[..],
            "packet {i} carries its own frame"
        );
        assert!(redundant.len() <= 1, "packet {i}: {redundant:?}");
        let Some(copy) = redundant.first() else {
            continue;
        };
        assert!(copy.timestamp_offset <= MAX_RED_OFFSET, "packet {i}");
        // The copy is the packet sent just before, whatever lies between them.
        let (prev_k, prev_data) = &stream[i - 1];
        assert_eq!(copy.timestamp_offset, (k - prev_k) * FRAME, "packet {i}");
        assert_eq!(copy.payload, &prev_data[..], "packet {i}");
    }

    let copies = |i: usize| RedDecoder::decode(&packets[i].1).unwrap().len() - 1;
    // Nothing to copy before the first packet.
    assert_eq!(copies(0), 0);
    // After the 200 ms gap, the sound's first packet carries the 1-byte DTX packet.
    assert_eq!(copies(4), 1);
    let after_short_gap = RedDecoder::decode(&packets[4].1).unwrap();
    assert_eq!(after_short_gap[0].payload, [0xfc]);
    // After the 400 ms gap, no copy: its offset would not fit. The packet after it has one again.
    assert_eq!(copies(7), 0);
    assert_eq!(copies(8), 1);
}
