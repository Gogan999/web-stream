//! Opus DTX leaves gaps in the audio stream (GOAL-50 lever E9): in silence the encoder sends the
//! first three 1-byte DTX packets, then nothing until a refresh frame up to 400 ms later. This
//! checks the RTP side of such a stream while RED (RFC 2198) is on, since that is where a gap could
//! go wrong: the timestamp has to jump by the samples left out while the sequence numbers stay
//! consecutive (RFC 7587), and the redundant copy in each packet has to be the packet sent just
//! before it, never one from the far side of a gap (G-D22). str0m keeps RED history per packet
//! written and drops it when a packet goes out as plain Opus, which the third DTX packet of a run
//! does, so the first packet after the gap has no copy. It also drops a copy whose timestamp offset
//! does not fit RED's 14 bits (16383 samples, about 341 ms at 48 kHz), so after a longer gap without
//! DTX, as a stalled capture leaves, the first packet goes out with no copy rather than a malformed
//! one.

use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::net::{Protocol, Receive};
use str0m::rtp::{RawPacket, RedDecoder};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tokio::net::UdpSocket;
use ws_proto::{AudioDirection, AudioPacket, SILENT_OPUS};
use ws_transport::{Transport, TransportConfig};

/// The payload types str0m gives Opus and its RED wrapper.
const OPUS: u8 = 111;
const RED: u8 = 63;
/// Samples per 10 ms frame at 48 kHz.
const FRAME: u32 = 480;
/// The largest timestamp offset a RED block header can carry.
const MAX_RED_OFFSET: u32 = 0x3fff;

/// One packet the encoder sends.
struct Sent {
    /// Its 10 ms frame index on the sample clock. Frames between two packets are the ones left out.
    frame: u32,
    data: Vec<u8>,
    /// The payload type it should go out with.
    pt: u8,
    /// It should carry a copy of the packet before it.
    copy: bool,
}

/// What the encoder sends for sound with silences in it, and how each packet should go out.
fn dtx_stream() -> Vec<Sent> {
    let packet = |frame, data, pt, copy| Sent {
        frame,
        data,
        pt,
        copy,
    };
    // A full frame, tagged with its index so a redundant copy can be traced back to it.
    let tone = |k: u32, copy| packet(k, vec![k as u8; 200], RED, copy);
    // What libopus returns for a frame it leaves out under DTX: the TOC byte alone. The third in a
    // row goes out as plain Opus.
    let dtx = |k: u32| packet(k, vec![0xfc], RED, true);
    let last_dtx = |k: u32| packet(k, vec![0xfc], OPUS, false);
    // What it returns for the refresh frame every 400 ms of digital silence.
    let refresh = |k: u32| packet(k, vec![0xfc, 0xff, 0xfe], RED, false);
    vec![
        // A copy of the silence a session starts with.
        tone(0, true),
        tone(1, true),
        tone(2, true),
        dtx(3),
        dtx(4),
        last_dtx(5),
        // A 200 ms gap, then sound: no copy of the DTX packet 20 frames back.
        tone(25, false),
        tone(26, true),
        dtx(27),
        dtx(28),
        last_dtx(29),
        // The rest of the 400 ms DTX run, then its refresh, which starts the next run.
        refresh(67),
        dtx(68),
        dtx(69),
        last_dtx(70),
        tone(90, false),
        tone(91, true),
        // 400 ms with no DTX packets before it: 40 frames is 19200 samples, too far back for a RED
        // offset.
        tone(131, false),
        tone(132, true),
    ]
}

/// The packets a peer should get for `stream`: the transport puts one frame of silence ahead of a
/// session's first audio, which makes every frame one later than that first packet.
fn with_silence(stream: Vec<Sent>) -> Vec<Sent> {
    let silence = Sent {
        frame: 0,
        data: SILENT_OPUS.to_vec(),
        pt: RED,
        copy: false,
    };
    let later = stream.into_iter().map(|p| Sent {
        frame: p.frame + 1,
        ..p
    });
    std::iter::once(silence).chain(later).collect()
}

/// RTP header, decrypted payload of each audio packet the peer got.
async fn run(stream: &[Sent]) -> Vec<(str0m::rtp::RtpHeader, Vec<u8>)> {
    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    // Audio goes out under RED, whatever the loss.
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
    while Instant::now() < deadline && packets.len() < stream.len() + 1 {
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
            let packet = &stream[sent];
            let capture_time = base + u64::from(packet.frame) * 10_000;
            if ws_proto::mono_now() >= capture_time {
                transport.send_audio(AudioPacket {
                    direction: AudioDirection::Playback,
                    sequence: sent as u64,
                    capture_time,
                    sample_rate: 48_000,
                    channels: 2,
                    data: Bytes::from(packet.data.clone()),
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
    let packets = run(&dtx_stream()).await;
    let stream = with_silence(dtx_stream());
    assert_eq!(packets.len(), stream.len(), "every packet arrived");

    let (first, _) = &packets[0];
    for (i, ((header, payload), sent)) in packets.iter().zip(&stream).enumerate() {
        assert_eq!(*header.payload_type, sent.pt, "packet {i}");
        // Consecutive sequence numbers: a gap is not loss.
        assert_eq!(
            header.sequence_number,
            first.sequence_number.wrapping_add(i as u16),
            "packet {i}"
        );
        // The timestamp follows the capture time, so it jumps over the frames DTX left out.
        assert_eq!(
            header.timestamp.wrapping_sub(first.timestamp),
            sent.frame * FRAME,
            "packet {i} (frame {})",
            sent.frame
        );
        if sent.pt == OPUS {
            assert_eq!(payload, &sent.data, "packet {i} is its own frame alone");
            continue;
        }

        let blocks = RedDecoder::decode(payload).unwrap();
        let (primary, redundant) = blocks.split_last().unwrap();
        assert!(primary.is_primary);
        assert_eq!(primary.pt, OPUS);
        assert_eq!(
            primary.payload,
            &sent.data[..],
            "packet {i} carries its own frame"
        );
        assert_eq!(
            redundant.len(),
            usize::from(sent.copy),
            "packet {i}: {redundant:?}"
        );
        let Some(copy) = redundant.first() else {
            continue;
        };
        assert!(copy.timestamp_offset <= MAX_RED_OFFSET, "packet {i}");
        // The copy is the packet sent just before.
        let before = &stream[i - 1];
        assert_eq!(
            copy.timestamp_offset,
            (sent.frame - before.frame) * FRAME,
            "packet {i}"
        );
        assert_eq!(copy.payload, &before.data[..], "packet {i}");
    }
}
