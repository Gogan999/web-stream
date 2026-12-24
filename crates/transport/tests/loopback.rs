//! The transport against a plain str0m peer playing the browser, over real UDP on localhost:
//! negotiation, video delivery, data channels both ways and keyframe requests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::change::SdpOffer;
use str0m::media::{KeyframeRequestKind, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;
use ws_proto::{DisplayId, EncodedFrame, VideoCodec, channels};
use ws_transport::{Transport, TransportConfig, TransportEvent};

fn frame(index: u64, keyframe: bool) -> EncodedFrame {
    let mut data = vec![
        0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80,
    ];
    data.extend_from_slice(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }]);
    data.extend(std::iter::repeat_n(index as u8, 3000));
    EncodedFrame {
        lane: 0,
        display: DisplayId(0),
        codec: VideoCodec::H264,
        frame_index: index,
        keyframe,
        recovers_from: None,
        capture_time: index * 16_667,
        encode_start_time: index * 16_667,
        encode_done_time: index * 16_667 + 2_000,
        width: 1920,
        height: 1080,
        data: Bytes::from(data),
    }
}

#[tokio::test]
async fn browser_peer_gets_video_and_data() {
    let _shared = REAL_TIME.read().await;
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();

    let sunk = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = |into: Arc<std::sync::Mutex<Vec<Vec<u8>>>>| -> ws_transport::InputSink {
        Box::new(move |data: &[u8]| into.lock().unwrap().push(data.to_vec()))
    };

    let offer = transport.offer().await.unwrap();
    assert!(offer.contains("a=ice-lite"));
    assert!(offer.contains("playout-delay"));
    assert!(offer.contains("H264"));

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

    let mut buf = vec![0u8; 2048];
    let mut video_mid = None;
    let mut got_video = 0usize;
    let mut open = Vec::new();
    let mut sent_data = false;
    let mut host_connected = false;
    let mut host_data = Vec::new();
    let mut keyframe_requests = 0;
    let mut asked_keyframe = false;
    let mut next_frame = 0u64;
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(e) => match e {
                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                        video_mid.get_or_insert(m.mid);
                    }
                    Event::MediaData(d) if Some(d.mid) == video_mid => got_video += 1,
                    Event::ChannelOpen(id, label) => open.push((id, label)),
                    _ => {}
                },
            }
        };

        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => {
                    host_connected = true;
                    assert!(!transport.set_input_sink(sink(sunk.clone()), 0));
                    assert!(transport.set_input_sink(sink(sunk.clone()), 1));
                }
                TransportEvent::Data { channel, data, .. } => host_data.push((channel, data)),
                TransportEvent::KeyframeNeeded(_) => keyframe_requests += 1,
                _ => {}
            }
        }

        if host_connected && next_frame < 30 {
            transport.send_video(frame(next_frame, next_frame == 0));
            next_frame += 1;
        }
        if open.len() == 4 && !sent_data {
            sent_data = true;
            for (id, _) in &open {
                rtc.channel(*id).unwrap().write(true, b"ping").unwrap();
            }
            continue;
        }
        if got_video > 0 && !asked_keyframe {
            if let Some(mid) = video_mid {
                asked_keyframe = true;
                rtc.writer(mid)
                    .unwrap()
                    .request_keyframe(None, KeyframeRequestKind::Pli)
                    .unwrap();
                continue;
            }
        }
        if got_video > 0
            && host_data.len() == 2
            && sunk.lock().unwrap().len() == 2
            && keyframe_requests >= 2
        {
            break;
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

    assert!(host_connected, "host never connected");
    assert!(got_video > 0, "no video reached the peer");
    let mut labels: Vec<_> = open.iter().map(|(_, l)| l.as_str()).collect();
    labels.sort();
    assert_eq!(
        labels,
        [
            channels::CONTROL,
            channels::FILE,
            channels::INPUT,
            channels::INPUT_MOTION
        ]
    );
    let mut data_labels: Vec<_> = host_data.iter().map(|(c, _)| *c).collect();
    data_labels.sort();
    assert_eq!(data_labels, [channels::CONTROL, channels::FILE]);
    assert!(host_data.iter().all(|(_, d)| d == b"ping"));
    assert_eq!(*sunk.lock().unwrap(), [b"ping".to_vec(), b"ping".to_vec()]);
    // One on connect, one for the PLI.
    assert!(
        keyframe_requests >= 2,
        "keyframe requests: {keyframe_requests}"
    );

    assert!(
        transport
            .send_data(channels::CONTROL, false, b"hello".to_vec())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn no_keyframe_requests_without_a_session() {
    let _shared = REAL_TIME.read().await;
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    for i in 0..5 {
        transport.send_video(frame(i, i == 0));
    }
    let ev = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
    assert!(ev.is_err(), "unexpected event: {ev:?}");
}

#[tokio::test]
async fn offers_every_extra_udp_port_and_skips_ones_in_use() {
    let _shared = REAL_TIME.read().await;
    let free = {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap().port()
    };
    let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        public_ips: vec!["203.0.113.9".parse().unwrap()],
        udp_port: 0,
        extra_udp_ports: vec![free, taken_port, free],
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    let offer = transport.offer().await.unwrap();
    let udp_ports = |ip: &str| -> Vec<u16> {
        offer
            .lines()
            .filter(|l| l.starts_with("a=candidate"))
            .filter_map(|l| {
                let f: Vec<_> = l.split_whitespace().collect();
                (f[2].eq_ignore_ascii_case("udp") && f[4] == ip).then(|| f[5].parse().unwrap())
            })
            .collect()
    };
    let local = udp_ports("127.0.0.1");
    assert_eq!(local.len(), 2, "{local:?}");
    assert!(local.contains(&free) && !local.contains(&taken_port));
    // The public address is offered on each bound port.
    let mut public = udp_ports("203.0.113.9");
    let mut want = local.clone();
    public.sort();
    want.sort();
    assert_eq!(public, want);
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let _ = sock.send_to(&[0x80; 50], ("127.0.0.1", free)).await;
    assert!(transport.offer().await.is_ok());
}

#[tokio::test]
async fn junk_and_bad_tcp_are_ignored() {
    let _shared = REAL_TIME.read().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: Some(0),
        ..Default::default()
    })
    .await
    .unwrap();
    let offer = transport.offer().await.unwrap();
    let port = |proto: &str| -> u16 {
        offer
            .lines()
            .find(|l| {
                l.starts_with("a=candidate")
                    && l.split_whitespace().nth(2).map(str::to_lowercase) == Some(proto.into())
            })
            .and_then(|l| l.split_whitespace().nth(5))
            .unwrap()
            .parse()
            .unwrap()
    };
    // A UDP flood of junk.
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for _ in 0..5_000 {
        let _ = sock.send_to(&[0x80; 200], ("127.0.0.1", port("udp"))).await;
    }
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port("tcp")))
        .await
        .unwrap();
    tcp.write_all(&[0, 4, 1, 2, 3, 4]).await.unwrap();
    let mut b = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(1), tcp.read(&mut b)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
    assert!(transport.offer().await.is_ok());
    while let Ok(ev) = events.try_recv() {
        assert_ne!(ev, TransportEvent::Connected);
    }
}

#[tokio::test]
async fn offer_advertises_public_addresses() {
    let _shared = REAL_TIME.read().await;
    let (transport, _events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        public_ips: vec![[198, 51, 100, 7].into()],
        udp_port: 0,
        tcp_port: Some(0),
        ..Default::default()
    })
    .await
    .unwrap();
    let candidates = |sdp: &str| -> Vec<String> {
        sdp.lines()
            .filter(|l| l.starts_with("a=candidate"))
            .map(str::to_string)
            .collect()
    };
    let plain = candidates(&transport.offer().await.unwrap());
    assert_eq!(plain.len(), 4, "{plain:?}");
    assert_eq!(
        plain.iter().filter(|l| l.contains("198.51.100.7")).count(),
        2
    );

    let offer = transport
        .offer_reachable_at(vec![
            [203, 0, 113, 9].into(),
            [198, 51, 100, 7].into(),
            [127, 0, 0, 1].into(),
        ])
        .await
        .unwrap();
    let reachable = candidates(&offer);
    assert_eq!(reachable.len(), 6, "{reachable:?}");
    assert_eq!(
        reachable
            .iter()
            .filter(|l| l.contains("203.0.113.9"))
            .count(),
        2
    );
}

/// The browser's bitrate setting in the timed tests.
const PEER_VIDEO_BPS: u64 = 8_000_000;
/// The transport's ceiling for [`PEER_VIDEO_BPS`], as the host sets it.
const PEER_MAX_BPS: u64 = PEER_VIDEO_BPS * 100 / 75 + 500_000;

/// A frame of `bytes` total for the load test.
fn sized_frame(index: u64, keyframe: bool, bytes: usize) -> EncodedFrame {
    let mut f = frame(index, keyframe);
    let mut data = f.data.to_vec();
    data.resize(bytes.max(data.len()), index as u8 | 1);
    f.data = Bytes::from(data);
    f
}

/// The real-time tests stream at full rate for seconds and check timing.
static REAL_TIME: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Heavy motion: a constant-bitrate encoder fills every frame to its budget (bitrate / fps),
/// following the bandwidth estimate as the host does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_frames_at_the_target_bitrate_need_almost_no_keyframes() {
    let _alone = REAL_TIME.write().await;
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ws_transport=debug")
        .with_test_writer()
        .try_init();
    const FPS: u64 = 60;
    const HEADROOM_PCT: u64 = 75;
    const MAX_KEYFRAMES: u32 = 2;
    const FRAME: Duration = Duration::from_micros(1_000_000 / FPS);
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        max_bitrate_bps: PEER_MAX_BPS,
        ..Default::default()
    })
    .await
    .unwrap();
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

    let mut buf = vec![0u8; 2048];
    let mut connected_at = None;
    let mut encoder_bps = TransportConfig::default().initial_bitrate_bps * HEADROOM_PCT / 100;
    let mut keyframe_requests = 0u32;
    let mut index = 0u64;
    let mut next_frame = Instant::now();
    let mut keyframe_due = true;
    let mut held = None;
    let mut got_video = 0usize;

    loop {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::MediaData(_)) => got_video += 1,
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => connected_at = Some(Instant::now()),
                TransportEvent::KeyframeNeeded(_) => {
                    keyframe_due = true;
                    if connected_at.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                        keyframe_requests += 1;
                    }
                }
                TransportEvent::TargetBitrate(bps) => {
                    let target = (bps * HEADROOM_PCT / 100).min(PEER_VIDEO_BPS);
                    let step = if target < encoder_bps { 50 } else { 10 };
                    if target.abs_diff(encoder_bps) * step >= encoder_bps {
                        encoder_bps = target;
                    }
                }
                _ => {}
            }
        }
        let Some(started) = connected_at else {
            let got = recv_until(&sock, &mut buf, timeout).await;
            rtc.handle_input(input(got, &buf, local)).unwrap();
            continue;
        };
        if started.elapsed() > Duration::from_secs(4) {
            break;
        }
        let now = Instant::now();
        if now >= next_frame {
            next_frame = (next_frame + FRAME).max(now + FRAME / 2);
            let budget = (encoder_bps / FPS / 8) as usize;
            let bytes = if keyframe_due { budget * 2 } else { budget };
            let frame = sized_frame(index, keyframe_due, bytes);
            keyframe_due = false;
            index += 1;
            if index % FPS == 30 {
                held = Some(frame);
            } else {
                if let Some(held) = held.take() {
                    transport.send_video(held);
                }
                transport.send_video(frame);
            }
        }
        let got = recv_until(&sock, &mut buf, timeout).await;
        rtc.handle_input(input(got, &buf, local)).unwrap();
    }
    assert!(got_video > 0, "no video reached the peer");
    assert!(
        keyframe_requests <= MAX_KEYFRAMES,
        "steady full frames forced {keyframe_requests} keyframes in 3.5 s (encoder at {encoder_bps} b/s)"
    );
}

/// Packet loss is repaired by resends (NACK/RTX).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_packets_are_resent_not_keyframed() {
    let _alone = REAL_TIME.write().await;
    let _ = tracing_subscriber::fmt()
        .with_env_filter("ws_transport=debug")
        .with_test_writer()
        .try_init();
    const FPS: u64 = 60;
    const HEADROOM_PCT: u64 = 75;
    const MAX_KEYFRAMES: u32 = 2;
    const FRAME: Duration = Duration::from_micros(1_000_000 / FPS);
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        max_bitrate_bps: PEER_MAX_BPS,
        ..Default::default()
    })
    .await
    .unwrap();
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

    let mut buf = vec![0u8; 2048];
    let mut connected_at = None;
    let mut encoder_bps = TransportConfig::default().initial_bitrate_bps * HEADROOM_PCT / 100;
    let mut keyframe_requests = 0u32;
    let mut index = 0u64;
    let mut next_frame = Instant::now();
    let mut keyframe_due = true;
    let mut held = None;
    let mut got_video = 0usize;
    let mut broken = 0usize;
    let mut dropped = 0usize;
    let mut big = 0usize;
    let every = 50;

    loop {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::MediaData(d)) => {
                    got_video += 1;
                    if !d.contiguous {
                        broken += 1;
                    }
                }
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => connected_at = Some(Instant::now()),
                TransportEvent::KeyframeNeeded(_) => {
                    keyframe_due = true;
                    if connected_at.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                        keyframe_requests += 1;
                    }
                }
                TransportEvent::TargetBitrate(bps) => {
                    let target = (bps * HEADROOM_PCT / 100).min(PEER_VIDEO_BPS);
                    let step = if target < encoder_bps { 50 } else { 10 };
                    if target.abs_diff(encoder_bps) * step >= encoder_bps {
                        encoder_bps = target;
                    }
                }
                _ => {}
            }
        }
        let Some(started) = connected_at else {
            let got = recv_until(&sock, &mut buf, timeout).await;
            rtc.handle_input(input(got, &buf, local)).unwrap();
            continue;
        };
        if started.elapsed() > Duration::from_secs(4) {
            break;
        }
        let now = Instant::now();
        if now >= next_frame {
            next_frame = (next_frame + FRAME).max(now + FRAME / 2);
            let budget = (encoder_bps / FPS / 8) as usize;
            let bytes = if keyframe_due { budget * 2 } else { budget };
            let frame = sized_frame(index, keyframe_due, bytes);
            keyframe_due = false;
            index += 1;
            if index % FPS == 30 {
                held = Some(frame);
            } else {
                if let Some(held) = held.take() {
                    transport.send_video(held);
                }
                transport.send_video(frame);
            }
        }
        let got = recv_until(&sock, &mut buf, timeout).await;
        if let Some((n, _)) = got {
            if n > 600 {
                big += 1;
                if big % every == 0 {
                    dropped += 1;
                    continue;
                }
            }
        }
        rtc.handle_input(input(got, &buf, local)).unwrap();
    }
    assert!(dropped > 20, "only {dropped} packets dropped");
    assert_eq!(broken, 0, "{broken} frames arrived with packets missing");
    assert!(
        keyframe_requests <= MAX_KEYFRAMES,
        "losing {dropped} packets forced {keyframe_requests} keyframes"
    );
    assert!(got_video > 200, "only {got_video} frames arrived");
}

/// A frame the transport could not send is skipped over: it asks the encoder for a frame built
/// without it ([`TransportEvent::FramesLost`]), sends that frame, and needs no keyframe.
#[tokio::test]
async fn a_dropped_frame_is_skipped_over_without_a_keyframe() {
    let _alone = REAL_TIME.write().await;
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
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

    const SKIPPED: u64 = 10;
    const UNREPAIRED: u64 = 30;
    let mut buf = vec![0u8; 2048];
    let mut connected = false;
    let mut lost = Vec::new();
    let mut keyframe_requests = 0;
    let mut repair_due = None;
    let mut got_video = 0usize;
    let mut index = 0u64;
    let mut next_frame = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(10);

    while Instant::now() < deadline && keyframe_requests < 2 {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::MediaData(_)) => got_video += 1,
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => connected = true,
                TransportEvent::KeyframeNeeded(_) => keyframe_requests += 1,
                TransportEvent::FramesLost(_, from) => {
                    if lost.is_empty() {
                        repair_due = Some(from);
                    }
                    lost.push(from);
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if connected && now >= next_frame {
            next_frame = now + Duration::from_millis(10);
            let mut f = frame(index, index == 0);
            f.recovers_from = repair_due.take();
            if index != SKIPPED && index != UNREPAIRED {
                transport.send_video(f);
            }
            index += 1;
        }
        let got = recv_until(&sock, &mut buf, timeout).await;
        rtc.handle_input(input(got, &buf, local)).unwrap();
    }

    assert_eq!(lost, [SKIPPED, UNREPAIRED], "frames lost");
    assert_eq!(keyframe_requests, 2);
    assert!(
        got_video >= UNREPAIRED as usize - 3,
        "{got_video} frames arrived"
    );
}

/// Waits for one datagram until `timeout` and returns its length and source.
async fn recv_until(
    sock: &UdpSocket,
    buf: &mut [u8],
    timeout: Instant,
) -> Option<(usize, std::net::SocketAddr)> {
    let wait = timeout
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(2));
    tokio::time::timeout(wait, sock.recv_from(buf))
        .await
        .ok()?
        .ok()
}

fn input(
    got: Option<(usize, std::net::SocketAddr)>,
    buf: &[u8],
    local: std::net::SocketAddr,
) -> Input<'_> {
    match got {
        Some((n, source)) => Input::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source,
                destination: local,
                contents: buf[..n].try_into().unwrap(),
            },
        ),
        None => Input::Timeout(Instant::now()),
    }
}

/// On a fast link the bandwidth estimate climbs well past 10 Mb/s within a few seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bandwidth_estimate_climbs_past_the_timer_tick() {
    let _alone = REAL_TIME.write().await;
    const WANT_BPS: u64 = 25_000_000;
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        max_bitrate_bps: 200_000_000,
        ..Default::default()
    })
    .await
    .unwrap();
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

    let mut buf = vec![0u8; 2048];
    let mut connected_at = None;
    let mut best = 0;
    let mut index = 0u64;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => connected_at = Some(Instant::now()),
                TransportEvent::TargetBitrate(bps) => best = best.max(bps),
                _ => {}
            }
        }
        if let Some(t) = connected_at {
            if best > WANT_BPS || t.elapsed() > Duration::from_secs(4) {
                break;
            }
            if index < t.elapsed().as_millis() as u64 / 100 {
                transport.send_video(frame(index, index == 0));
                index += 1;
            }
        }
        let got = recv_until(&sock, &mut buf, timeout).await;
        rtc.handle_input(input(got, &buf, local)).unwrap();
        while let Ok((n, source)) = sock.try_recv_from(&mut buf) {
            rtc.handle_input(input(Some((n, source)), &buf, local))
                .unwrap();
        }
    }
    assert!(connected_at.is_some(), "never connected");
    assert!(
        best > WANT_BPS,
        "bandwidth estimate peaked at {best} b/s on localhost"
    );
}

/// The most bytes that reached the peer within 50 ms, of `(when, bytes)` after `from`.
fn largest_burst(got: &[(Instant, usize)], from: Instant) -> usize {
    let got: Vec<_> = got.iter().filter(|(at, _)| *at >= from).collect();
    (0..got.len())
        .map(|i| {
            got[i..]
                .iter()
                .take_while(|(at, _)| *at - got[i].0 < Duration::from_millis(50))
                .map(|(_, n)| n)
                .sum()
        })
        .max()
        .unwrap_or(0)
}

/// Once the estimate covers the ceiling str0m sends no more probes, which hold up game audio, and a
/// raised ceiling brings them back. This leans on what str0m does with a desired bitrate of 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_covered_ceiling_is_not_probed_until_it_is_raised() {
    let _alone = REAL_TIME.write().await;
    const CEILING_BPS: u64 = 12_000_000;
    const RAISED_BPS: u64 = 40_000_000;
    // str0m probes for 15 ms at up to twice the ceiling: 45 kB. Half of that is one; the small frames
    // and the keep-alive padding stay far below.
    const PROBE: usize = 22_500;
    const SETTLE: Duration = Duration::from_secs(7);
    // From an estimate that lets probing go on: a second to the next one, and time for what it stops.
    const RESETTLE: Duration = Duration::from_secs(3);
    // Two of the 5 s between probes.
    const QUIET: Duration = Duration::from_secs(11);
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        max_bitrate_bps: CEILING_BPS,
        ..Default::default()
    })
    .await
    .unwrap();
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

    let mut buf = vec![0u8; 2048];
    let mut connected_at = None;
    let mut estimate = 0;
    let mut covered = false;
    // No probe may arrive from here on until the raise.
    let mut quiet_from = None;
    let mut index = 0u64;
    let mut received = Vec::new();
    let mut raised_at = None;
    let (mut start_up, mut quiet) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(40);
    // Once raised it ends by itself, however late that was.
    while raised_at.is_some() || Instant::now() < deadline {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            match ev {
                TransportEvent::Connected => {
                    let now = Instant::now();
                    connected_at = Some(now);
                    quiet_from = Some(now + SETTLE);
                }
                TransportEvent::Stats(s) => {
                    estimate = s.bwe.unwrap_or(estimate);
                    // As the session has it. A busy machine can bring the estimate down, and then
                    // probing is right.
                    let share = if covered { 90 } else { 95 };
                    covered = estimate >= CEILING_BPS / 100 * share;
                    if !covered {
                        quiet_from = quiet_from.max(Some(Instant::now() + RESETTLE));
                    }
                }
                _ => {}
            }
        }
        if let Some(t) = connected_at {
            if index < t.elapsed().as_millis() as u64 / 100 {
                transport.send_video(frame(index, index == 0));
                index += 1;
            }
            let from = quiet_from.expect("set on connecting");
            if raised_at.is_none() && Instant::now() > from + QUIET {
                start_up = largest_burst(&received, t);
                quiet = largest_burst(&received, from);
                assert!(
                    estimate < RAISED_BPS / 100 * 90,
                    "an estimate of {estimate} b/s covers the raised ceiling too"
                );
                transport.set_max_bitrate(RAISED_BPS);
                raised_at = Some(Instant::now());
            }
            if raised_at.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                break;
            }
        }
        let mut got = recv_until(&sock, &mut buf, timeout).await;
        loop {
            if let Some((n, _)) = got {
                received.push((Instant::now(), n));
            }
            rtc.handle_input(input(got, &buf, local)).unwrap();
            got = sock.try_recv_from(&mut buf).ok();
            if got.is_none() {
                break;
            }
        }
    }
    let raised_at = raised_at.unwrap_or_else(|| {
        panic!("the estimate, last {estimate} b/s, never covered the ceiling for {QUIET:?}")
    });
    assert!(start_up > PROBE, "no start-up probe: {start_up} bytes");
    assert!(quiet < PROBE, "probed a covered ceiling: {quiet} bytes");
    let raised = largest_burst(&received, raised_at);
    assert!(raised > PROBE, "no probe for the raise: {raised} bytes");
}

/// The second video stream is its own track: its frames reach the peer on the second video mid and
/// never on the first, and each stream keeps its own frame numbers.
#[tokio::test]
async fn the_second_stream_is_its_own_track() {
    let _shared = REAL_TIME.read().await;
    let (transport, mut events) = Transport::start(TransportConfig {
        ips: vec![[127, 0, 0, 1].into()],
        udp_port: 0,
        tcp_port: None,
        ..Default::default()
    })
    .await
    .unwrap();
    let offer = transport.offer().await.unwrap();
    assert_eq!(offer.matches("m=video").count(), ws_transport::LANES);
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

    let mut buf = vec![0u8; 2048];
    let mut mids = Vec::new();
    let mut got = [0usize; 2];
    let mut connected = false;
    let mut next = [0u64; 2];
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && got[1] < 3 {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    sock.send_to(&t.contents, t.destination).await.unwrap();
                }
                Output::Event(Event::MediaAdded(m)) if m.kind == MediaKind::Video => {
                    mids.push(m.mid)
                }
                Output::Event(Event::MediaData(d)) => {
                    if let Some(i) = mids.iter().position(|m| *m == d.mid) {
                        got[i] += 1;
                    }
                }
                Output::Event(_) => {}
            }
        };
        while let Ok(ev) = events.try_recv() {
            if matches!(ev, TransportEvent::Connected) {
                connected = true;
            }
        }
        if connected && next[1] < 10 {
            let mut f = frame(next[1], next[1] == 0);
            f.lane = 1;
            transport.send_video(f);
            next[1] += 1;
        }
        let got_packet = recv_until(&sock, &mut buf, timeout).await;
        rtc.handle_input(input(got_packet, &buf, local)).unwrap();
    }
    assert_eq!(mids.len(), 2, "two video tracks offered");
    assert!(got[1] >= 3, "second stream delivered {} frames", got[1]);
    assert_eq!(got[0], 0, "the first stream carried the second's frames");
}
