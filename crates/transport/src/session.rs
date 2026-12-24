//! One WebRTC peer connection to the browser, wrapping a str0m `Rtc`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use ws_proto::{AudioPacket, EncodedFrame, VideoCodec, channels};

use crate::redundancy::Redundancy;
use crate::{Error, TransportConfig, TransportEvent, TransportStats};

/// RTP header extension id for playout-delay.
const PLAYOUT_DELAY_EXT_ID: u8 = 5;
/// The file channel may hold at most this much unsent data.
const FILE_MAX_BUFFERED: usize = 64 * 1024;
/// Longest the frames behind a keyframe (or a repair) are exempt from the late-frame drop.
const KEYFRAME_DRAIN_MAX: Duration = Duration::from_millis(250);
/// Timeouts due within this are run at once rather than slept for (see [`Session::poll`]).
const TIMER_SLACK: Duration = Duration::from_millis(1);
/// The longest Opus frame str0m keeps whole under RED.
const MAX_RED_PRIMARY: usize = 1119;
/// Most timeouts [`Session::poll`] runs early before it returns.
const MAX_EARLY_TIMEOUTS: usize = 256;
/// When the file channel drains below this, [`TransportEvent::ChannelLow`].
const FILE_LOW: usize = 16 * 1024;
/// Sent video packets kept for resends: [`TransportConfig::max_resend_age`] of video at 150 Mb/s.
const RTX_CACHE_PACKETS: usize = 4096;
/// The estimate covers the ceiling from this share of it on, in percent...
const COVERED_PCT: u64 = 95;
/// ...and until it falls below this one, so that small changes do not start the probes again.
const UNCOVERED_PCT: u64 = 90;
/// Stats reports, one a second, from connecting until probing may stop. The last of them may stop it.
const STARTUP_REPORTS: u32 = 4;

/// What happened to a frame handed to [`Session::write_video`].
#[derive(Debug, PartialEq, Eq)]
pub enum VideoWrite {
    Sent,
    /// The send queue was too far behind.
    Late,
    /// An earlier frame this one builds on never went out.
    Broken,
    /// Not connected, or a codec the browser did not accept.
    Skipped,
}

/// How many video streams a session carries: the main display, and a second monitor.
pub const LANES: usize = 2;

/// What a session tracks for one video stream.
#[derive(Default)]
struct LaneState {
    /// When the last keyframe went into the send queue, while the queue has not emptied since.
    keyframe_draining: Option<Instant>,
    /// `frame_index` a non-keyframe must have to be sent: the one right after the last frame sent.
    next_index: Option<u64>,
    /// Codec of the last frame we could not send, to log once.
    unsupported_codec: Option<VideoCodec>,
}

pub struct Session {
    rtc: Rtc,
    pending: Option<SdpPendingOffer>,
    video: [Mid; LANES],
    lanes: [LaneState; LANES],
    audio: Mid,
    redundancy: Redundancy,
    /// The receiver answered with RED.
    red_negotiated: bool,
    /// Overrides [`Redundancy`], for tests and measurements.
    pub force_redundancy: Option<bool>,
    channels: HashMap<ChannelId, &'static str>,
    /// Media can flow: DTLS is up and ICE is not disconnected.
    connected: bool,
    dtls_up: bool,
    /// Disconnected has been reported since the last Connected.
    down: bool,
    max_resend_age: Duration,
    max_send_delay: Duration,
    probing: Probing,
}

/// How much bandwidth str0m is told we want, which is what it sizes its probes by (nothing else in
/// 0.24.1 uses it: pacing and keep-alive padding do not).
///
/// While the stream sends less than the estimate, str0m probes at twice that figure every 5 s, even
/// if the estimate is already above it: 100 KB in one go for a bitrate setting of 20 Mb/s. Game audio
/// sent meanwhile comes late, for an answer nobody needs. Only 0 stops it.
struct Probing {
    ceiling: u64,
    /// Reports taken, up to [`STARTUP_REPORTS`].
    reports: u32,
    /// The last one's estimate, once the start-up probes are done.
    estimate: Option<u64>,
    held: bool,
}

impl Probing {
    fn new(ceiling: u64) -> Self {
        Self {
            ceiling,
            reports: 0,
            estimate: None,
            held: false,
        }
    }

    fn set_ceiling(&mut self, bps: u64) {
        // More is wanted, so the estimate has to cover all of it again.
        self.held &= bps <= self.ceiling;
        self.ceiling = bps;
        self.update();
    }

    /// Takes the estimate of one stats report of a connected session.
    fn report(&mut self, estimate: Option<u64>) {
        let Some(estimate) = estimate else { return };
        self.reports = (self.reports + 1).min(STARTUP_REPORTS);
        if self.reports == STARTUP_REPORTS {
            self.estimate = Some(estimate);
            self.update();
        }
    }

    fn update(&mut self) {
        self.held = self
            .estimate
            .is_some_and(|estimate| covers(estimate, self.ceiling, self.held));
    }

    /// What str0m should be told now, in bits per second.
    fn desired_bps(&self) -> u64 {
        if self.held { 0 } else { self.ceiling }
    }
}

/// Whether `estimate` is enough for `ceiling`, given whether it was before.
fn covers(estimate: u64, ceiling: u64, before: bool) -> bool {
    let share = if before { UNCOVERED_PCT } else { COVERED_PCT };
    estimate.saturating_mul(100) >= ceiling.saturating_mul(share)
}

/// One thing str0m produced, handed to the sink given to [`Session::poll`] as it is produced.
pub enum Step<'a> {
    Transmit {
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &'a [u8],
    },
    Event(TransportEvent),
}

impl Session {
    /// Build a peer connection and the offer for the browser.
    pub fn offer(
        config: &TransportConfig,
        candidates: &[Candidate],
        now: Instant,
    ) -> Result<(Session, String), Error> {
        let rtc_config = RtcConfig::new()
            .set_ice_lite(true)
            .clear_codecs()
            .enable_h264(true)
            .enable_h265(true)
            .enable_av1(true)
            // With RED, which only receivers that answer with it get; see [`Redundancy`].
            .enable_opus(true, true)
            .set_extension(PLAYOUT_DELAY_EXT_ID, Extension::PlayoutDelay)
            .enable_bwe(Some(Bitrate::bps(config.initial_bitrate_bps)))
            .set_stats_interval(Some(Duration::from_secs(1)));
        let mut rtc = rtc_config.build(now);
        for c in candidates {
            rtc.add_local_candidate(c.clone());
        }

        let mut change = rtc.sdp_api();
        let video = [(); LANES]
            .map(|()| change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None));
        let audio = change.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let mut chans = HashMap::new();
        for (label, ordered, reliability) in [
            (channels::CONTROL, true, Reliability::Reliable),
            (channels::INPUT, true, Reliability::Reliable),
            (
                channels::INPUT_MOTION,
                false,
                Reliability::MaxRetransmits { retransmits: 0 },
            ),
            (channels::FILE, true, Reliability::Reliable),
        ] {
            let id = change.add_channel_with_config(ChannelConfig {
                label: label.to_string(),
                ordered,
                reliability,
                ..Default::default()
            });
            chans.insert(id, label);
        }
        let (offer, pending) = change
            .apply()
            .ok_or(Error::Negotiation("empty offer".into()))?;

        let session = Session {
            rtc,
            pending: Some(pending),
            video,
            audio,
            redundancy: Redundancy::default(),
            red_negotiated: false,
            force_redundancy: None,
            channels: chans,
            connected: false,
            dtls_up: false,
            down: false,
            max_resend_age: config.max_resend_age,
            max_send_delay: config.max_send_delay,
            probing: Probing::new(config.max_bitrate_bps),
            lanes: Default::default(),
        };
        Ok((session, offer.to_sdp_string()))
    }

    pub fn accept_answer(&mut self, sdp: &str) -> Result<(), Error> {
        let pending = self
            .pending
            .take()
            .ok_or(Error::Negotiation("no offer outstanding".into()))?;
        let answer =
            SdpAnswer::from_sdp_string(sdp).map_err(|e| Error::Negotiation(e.to_string()))?;
        self.rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| Error::Negotiation(e.to_string()))?;
        // str0m wraps as soon as RED is negotiated unless told not to.
        self.rtc.direct_api().set_red_send(self.audio, false);
        self.red_negotiated = self.rtc.writer(self.audio).is_some_and(|w| {
            w.payload_params()
                .any(|p| p.spec().codec == Codec::Opus && p.red().is_some())
        });
        for mid in self.video {
            if let Some(tx) = self.rtc.direct_api().stream_tx_by_mid(mid, None) {
                tx.set_rtx_cache(RTX_CACHE_PACKETS, self.max_resend_age, Some(0.15));
            }
        }
        self.apply_desired_bitrate();
        Ok(())
    }

    pub fn set_max_bitrate(&mut self, bps: u64) {
        self.update_probing(|p| p.set_ceiling(bps));
    }

    fn update_probing(&mut self, change: impl FnOnce(&mut Probing)) {
        let was = self.probing.held;
        change(&mut self.probing);
        if self.probing.held != was {
            ws_diag::diag!(
                "probe_hold",
                "on={} bwe_bps={:?} ceiling_bps={}",
                self.probing.held,
                self.probing.estimate,
                self.probing.ceiling
            );
        }
        self.apply_desired_bitrate();
    }

    fn apply_desired_bitrate(&mut self) {
        if self.pending.is_none() {
            let bps = Bitrate::bps(self.probing.desired_bps());
            self.rtc.bwe().set_desired_bitrate(bps);
        }
    }

    /// The local ICE ufrag.
    pub fn local_ufrag(&mut self) -> String {
        self.rtc.direct_api().local_ice_credentials().ufrag
    }

    /// Mark the session down; true if that is news.
    pub fn mark_down(&mut self) -> bool {
        self.connected = false;
        !std::mem::replace(&mut self.down, true)
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn add_remote_candidate(&mut self, candidate: &str) {
        let c = candidate.strip_prefix("a=").unwrap_or(candidate);
        match Candidate::from_sdp_string(c) {
            Ok(c) => self.rtc.add_remote_candidate(c),
            Err(e) => tracing::debug!("ignoring remote candidate {candidate:?}: {e}"),
        }
    }

    pub fn is_alive(&self) -> bool {
        self.rtc.is_alive()
    }

    pub fn accepts(
        &self,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
    ) -> bool {
        let Ok(contents) = data.try_into() else {
            return false;
        };
        self.rtc.accepts(&Input::Receive(
            Instant::now(),
            Receive {
                proto,
                source,
                destination,
                contents,
            },
        ))
    }

    pub fn receive(
        &mut self,
        now: Instant,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
    ) {
        let Ok(contents) = data.try_into() else {
            return;
        };
        if let Err(e) = self.rtc.handle_input(Input::Receive(
            now,
            Receive {
                proto,
                source,
                destination,
                contents,
            },
        )) {
            tracing::debug!("rtc input: {e}");
        }
    }

    pub fn timeout(&mut self, now: Instant) {
        if let Err(e) = self.rtc.handle_input(Input::Timeout(now)) {
            tracing::debug!("rtc timeout: {e}");
        }
    }

    /// How long the oldest unsent video packet has waited in the pacer.
    fn video_backlog(&mut self, lane: usize, now: Instant) -> Duration {
        let draining_since = self.lanes[lane].keyframe_draining;
        let mut api = self.rtc.direct_api();
        let Some(tx) = api.stream_tx_by_mid(self.video[lane], None) else {
            return Duration::ZERO;
        };
        let Some(first_unsent) = tx.queue_info().and_then(|q| q.first_unsent()) else {
            self.lanes[lane].keyframe_draining = None;
            return Duration::ZERO;
        };
        if let Some(k) = draining_since {
            if now.saturating_duration_since(k) < KEYFRAME_DRAIN_MAX {
                return Duration::ZERO;
            }
            self.lanes[lane].keyframe_draining = None;
        }
        now.saturating_duration_since(first_unsent)
    }

    /// The video pacer queue: age of the oldest unsent packet, and bytes and packets waiting.
    pub fn queue_diag(&mut self, lane: usize, now: Instant) -> (Duration, usize, usize) {
        let mut api = self.rtc.direct_api();
        let Some(q) = api
            .stream_tx_by_mid(self.video[lane], None)
            .and_then(|tx| tx.queue_info())
        else {
            return (Duration::ZERO, 0, 0);
        };
        let age = q
            .first_unsent()
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        (age, q.byte_size(), q.packet_count())
    }

    pub fn write_video(&mut self, frame: &EncodedFrame, now: Instant) -> VideoWrite {
        let lane = usize::from(frame.lane);
        if !self.connected || lane >= LANES {
            return VideoWrite::Skipped;
        }
        if !follows(self.lanes[lane].next_index, frame) {
            ws_diag::diag!(
                "broken_drop",
                "lane={lane} idx={} next={:?} recovers_from={:?}",
                frame.frame_index,
                self.lanes[lane].next_index,
                frame.recovers_from
            );
            tracing::debug!(
                index = frame.frame_index,
                "video frame after a gap; dropped"
            );
            return VideoWrite::Broken;
        }
        if !frame.keyframe && frame.recovers_from.is_none() {
            let backlog = self.video_backlog(lane, now);
            if backlog > self.max_send_delay {
                ws_diag::diag!(
                    "late_drop",
                    "lane={lane} idx={} backlog_ms={:.2}",
                    frame.frame_index,
                    backlog.as_secs_f64() * 1000.0
                );
                tracing::debug!(?backlog, "video frame late; dropped");
                return VideoWrite::Late;
            }
        }
        let Some(writer) = self.rtc.writer(self.video[lane]) else {
            return VideoWrite::Skipped;
        };
        let Some(pt) = video_pt(writer.payload_params(), frame.codec) else {
            if self.lanes[lane].unsupported_codec != Some(frame.codec) {
                tracing::warn!(codec = ?frame.codec, "browser did not negotiate this codec; dropping video");
                self.lanes[lane].unsupported_codec = Some(frame.codec);
            }
            return VideoWrite::Skipped;
        };
        let rtp_time = MediaTime::from_micros(frame.capture_time).rebase(Frequency::NINETY_KHZ);
        let in_pipeline =
            Duration::from_micros(frame.encode_done_time.saturating_sub(frame.capture_time));
        let wallclock = now.checked_sub(in_pipeline).unwrap_or(now);
        let zero = MediaTime::from_millis(0);
        match writer
            .playout_delay(zero, zero)
            .write(pt, wallclock, rtp_time, frame.data.to_vec())
        {
            Ok(()) => {
                if frame.keyframe || frame.recovers_from.is_some() {
                    self.lanes[lane].keyframe_draining = Some(now);
                }
                self.lanes[lane].next_index = Some(frame.frame_index + 1);
                VideoWrite::Sent
            }
            Err(e) => {
                tracing::debug!("video write: {e}");
                VideoWrite::Skipped
            }
        }
    }

    /// The first frame the browser has not been sent, once a keyframe has gone out.
    pub fn next_index(&self, lane: usize) -> Option<u64> {
        self.lanes[lane].next_index
    }

    /// Whether game audio goes out twice right now.
    fn redundant_audio(&self) -> bool {
        self.red_negotiated && self.force_redundancy.unwrap_or(self.redundancy.on())
    }

    pub fn write_audio(&mut self, packet: &AudioPacket, now: Instant) {
        if !self.connected {
            return;
        }
        // Under RED str0m splits a frame one byte sooner; such a frame goes out once. It drops the
        // second copy itself when the two do not fit together.
        // The switch applies when str0m payloads the frame, so this relies on the driver draining
        // after every write: two frames queued together would both get the later setting.
        let wrap = self.redundant_audio() && packet.data.len() <= MAX_RED_PRIMARY;
        self.rtc.direct_api().set_red_send(self.audio, wrap);
        let Some(writer) = self.rtc.writer(self.audio) else {
            return;
        };
        let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::Opus)
            .map(|p| p.pt())
        else {
            return;
        };
        let rtp_time =
            MediaTime::from_micros(packet.capture_time).rebase(Frequency::FORTY_EIGHT_KHZ);
        let age = Duration::from_micros(ws_proto::mono_now().saturating_sub(packet.capture_time));
        let wallclock = now.checked_sub(age).unwrap_or(now);
        if let Err(e) = writer.write(pt, wallclock, rtp_time, packet.data.to_vec()) {
            tracing::debug!("audio write: {e}");
        }
    }

    /// `Ok(false)` when the channel's buffer is full; wait for [`TransportEvent::ChannelLow`].
    pub fn write_data(&mut self, label: &str, binary: bool, data: &[u8]) -> Result<bool, Error> {
        let id = self
            .channels
            .iter()
            .find_map(|(id, l)| (*l == label).then_some(*id))
            .ok_or_else(|| Error::UnknownChannel(label.to_string()))?;
        let mut ch = self
            .rtc
            .channel(id)
            .ok_or(Error::ChannelNotOpen(label.to_string()))?;
        if label == channels::FILE && ch.buffered_amount() + data.len() > FILE_MAX_BUFFERED {
            return Ok(false);
        }
        ch.write(binary, data)
            .map_err(|e| Error::Negotiation(e.to_string()))
    }

    /// Drain everything str0m has to say until it only has a timeout left.
    pub fn poll(&mut self, mut out: impl FnMut(Step<'_>)) -> Instant {
        let mut early = 0;
        let mut fed: Option<Instant> = None;
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    let now = Instant::now();
                    if t > now + TIMER_SLACK
                        || early == MAX_EARLY_TIMEOUTS
                        || fed.is_some_and(|f| t <= f)
                    {
                        return t;
                    }
                    early += 1;
                    let at = t.max(now);
                    fed = Some(at);
                    if let Err(e) = self.rtc.handle_input(Input::Timeout(at)) {
                        tracing::debug!("rtc timeout: {e}");
                        return t;
                    }
                }
                Ok(Output::Transmit(t)) => out(Step::Transmit {
                    proto: t.proto,
                    source: t.source,
                    destination: t.destination,
                    data: &t.contents,
                }),
                Ok(Output::Event(e)) => {
                    if let Some(ev) = self.translate(e) {
                        out(Step::Event(ev));
                    }
                }
                Err(e) => {
                    tracing::warn!("rtc failed: {e}");
                    self.rtc.disconnect();
                    if self.mark_down() {
                        out(Step::Event(TransportEvent::Disconnected));
                    }
                    return Instant::now() + Duration::from_secs(1);
                }
            }
        }
    }

    fn translate(&mut self, event: Event) -> Option<TransportEvent> {
        Some(match event {
            Event::Connected => {
                self.dtls_up = true;
                self.connected = true;
                self.down = false;
                TransportEvent::Connected
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                if !self.mark_down() {
                    return None;
                }
                TransportEvent::Disconnected
            }
            Event::IceConnectionStateChange(
                IceConnectionState::Connected | IceConnectionState::Completed,
            ) if self.dtls_up && !self.connected => {
                self.connected = true;
                self.down = false;
                TransportEvent::Connected
            }
            Event::Closed => {
                if !self.mark_down() {
                    return None;
                }
                TransportEvent::Disconnected
            }
            Event::KeyframeRequest(req) if self.video.contains(&req.mid) => {
                let lane = self.video.iter().position(|m| *m == req.mid).unwrap_or(0);
                ws_diag::diag!(
                    "browser_keyframe_request",
                    "lane={lane} kind={:?}",
                    req.kind
                );
                tracing::debug!(lane, kind = ?req.kind, "browser asked for a keyframe");
                TransportEvent::KeyframeNeeded(lane as u8)
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. })
            | Event::EgressBitrateEstimate(BweKind::Remb { estimate, .. }) => {
                ws_diag::diag!("bwe", "bps={}", estimate.as_u64());
                TransportEvent::TargetBitrate(estimate.as_u64())
            }
            Event::MediaEgressStats(s) if self.video.contains(&s.mid) => {
                ws_diag::diag!(
                    "video_egress",
                    "nacks={} plis={} firs={} packets={} bytes={} loss={:?} rtt_ms={:?}",
                    s.nacks,
                    s.plis,
                    s.firs,
                    s.packets,
                    s.bytes,
                    s.loss,
                    s.rtt.map(|r| r.as_millis())
                );
                return None;
            }
            Event::ChannelOpen(id, _) => {
                let label = self.label(id)?;
                if label == channels::FILE {
                    if let Some(mut ch) = self.rtc.channel(id) {
                        ch.set_buffered_amount_low_threshold(FILE_LOW);
                    }
                }
                TransportEvent::ChannelOpen(label)
            }
            Event::ChannelClose(id) => TransportEvent::ChannelClosed(self.label(id)?),
            Event::ChannelBufferedAmountLow(id) => TransportEvent::ChannelLow(self.label(id)?),
            Event::ChannelData(d) => TransportEvent::Data {
                channel: self.label(d.id)?,
                binary: d.binary,
                data: d.data,
            },
            Event::MediaData(d) if d.mid == self.audio => TransportEvent::MicAudio(AudioPacket {
                direction: ws_proto::AudioDirection::Capture,
                sequence: **d.seq_range.end(),
                capture_time: d.time.rebase(Frequency::MICROS).numer(),
                sample_rate: 48_000,
                channels: d.params.spec().channels.unwrap_or(2),
                data: bytes::Bytes::copy_from_slice(&d.data),
            }),
            Event::PeerStats(s) => {
                let bwe = s.bwe_tx.map(|b| b.as_u64());
                // This estimate and not the event's, which is an average over 3 s and shows only part of
                // a sudden drop at first.
                if self.connected {
                    self.update_probing(|p| p.report(bwe));
                }
                let was = self.redundant_audio();
                self.redundancy.update(s.egress_loss_fraction);
                let on = self.redundant_audio();
                if on != was {
                    tracing::info!(on, loss = ?s.egress_loss_fraction, "redundant audio");
                }
                TransportEvent::Stats(TransportStats {
                    rtt: s.rtt,
                    egress_loss: s.egress_loss_fraction,
                    bwe,
                    bytes_tx: s.bytes_tx,
                    trouble: Default::default(),
                    redundant_audio: on,
                })
            }
            _ => return None,
        })
    }

    fn label(&self, id: ChannelId) -> Option<&'static str> {
        self.channels.get(&id).copied()
    }
}

/// Whether `frame` can be decoded after the frames sent so far.
fn follows(next_index: Option<u64>, frame: &EncodedFrame) -> bool {
    frame.keyframe
        || next_index.is_some_and(|next| {
            next == frame.frame_index
                || frame
                    .recovers_from
                    .is_some_and(|from| from <= next && next < frame.frame_index)
        })
}

/// Pick the payload type for the encoder's codec.
fn video_pt<'a>(
    params: impl Iterator<Item = &'a str0m::format::PayloadParams>,
    codec: VideoCodec,
) -> Option<Pt> {
    let want = match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::H265 => Codec::H265,
        VideoCodec::Av1 => Codec::Av1,
    };
    let mut best: Option<(Pt, bool)> = None;
    for p in params {
        let spec = p.spec();
        if spec.codec != want {
            continue;
        }
        let preferred = want != Codec::H264 || spec.format.packetization_mode == Some(1);
        if best.is_none_or(|(_, b)| preferred && !b) {
            best = Some((p.pt(), preferred));
        }
    }
    best.map(|(pt, _)| pt)
}

/// Local ICE candidates for the bound sockets, plus candidates for public addresses that
/// port-forward to them.
pub fn candidates(
    udp: &[SocketAddr],
    tcp: &[SocketAddr],
    public: &[std::net::IpAddr],
) -> Vec<Candidate> {
    let udp_host = |addr| Candidate::host(addr, "udp").ok();
    let tcp_host = |addr| {
        Candidate::builder()
            .tcp()
            .host(addr)
            .tcptype(TcpType::Passive)
            .build()
            .ok()
    };
    let mut out: Vec<Candidate> = udp.iter().filter_map(|a| udp_host(*a)).collect();
    out.extend(tcp.iter().filter_map(|a| tcp_host(*a)));
    let mut ports: Vec<u16> = Vec::new();
    for a in udp {
        if !ports.contains(&a.port()) {
            ports.push(a.port());
        }
    }
    for port in ports {
        out.extend(
            public
                .iter()
                .filter_map(|ip| udp_host(SocketAddr::new(*ip, port))),
        );
    }
    if let Some(base) = tcp.first() {
        out.extend(
            public
                .iter()
                .filter_map(|ip| tcp_host(SocketAddr::new(*ip, base.port()))),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ws_proto::DisplayId;

    fn frame(frame_index: u64, keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            lane: 0,
            display: DisplayId(0),
            codec: VideoCodec::H264,
            frame_index,
            keyframe,
            recovers_from: None,
            capture_time: 0,
            encode_start_time: 0,
            encode_done_time: 0,
            width: 1920,
            height: 1080,
            data: Default::default(),
        }
    }

    #[test]
    fn loss_doubles_the_audio_only_for_a_receiver_that_takes_red() {
        for takes_red in [true, false] {
            let now = Instant::now();
            let address = "127.0.0.1:9".parse().unwrap();
            let candidate = Candidate::host(address, "udp").unwrap();
            let (mut session, offer) =
                Session::offer(&TransportConfig::default(), &[candidate], now).unwrap();
            let mut peer = RtcConfig::new()
                .clear_codecs()
                .enable_h264(true)
                .enable_opus(true, takes_red)
                .build(now);
            let offer = str0m::change::SdpOffer::from_sdp_string(&offer).unwrap();
            let answer = peer.sdp_api().accept_offer(offer).unwrap();
            session.accept_answer(&answer.to_sdp_string()).unwrap();
            assert!(!session.redundant_audio(), "nothing lost yet");
            for _ in 0..20 {
                session.redundancy.update(Some(0.2));
            }
            assert_eq!(session.redundant_audio(), takes_red);
        }
    }

    /// What the host sets for a bitrate setting of 20 Mb/s.
    const CEILING: u64 = 27_166_666;

    #[test]
    fn a_covered_ceiling_stays_covered_until_well_below_it() {
        for (pct, before, covered) in [
            (94, false, false),
            (95, false, true),
            (94, true, true),
            (90, true, true),
            (89, true, false),
            (200, false, true),
        ] {
            assert_eq!(covers(pct, 100, before), covered, "{pct}% {before}");
        }
        assert!(covers(u64::MAX, CEILING, false));
        assert!(!covers(0, CEILING, true));
    }

    /// Past the start-up probes, with the ceiling covered.
    fn held() -> Probing {
        let mut p = Probing::new(CEILING);
        for _ in 0..STARTUP_REPORTS {
            p.report(Some(CEILING));
        }
        assert_eq!(p.desired_bps(), 0);
        p
    }

    #[test]
    fn a_collapsed_estimate_is_probed_again() {
        let mut p = held();
        p.report(None);
        assert_eq!(p.desired_bps(), 0, "no news");
        p.report(Some(400_000));
        assert_eq!(p.desired_bps(), CEILING);
        // Back up, it has to cover the ceiling anew.
        p.report(Some(CEILING / 100 * 92));
        assert_eq!(p.desired_bps(), CEILING);
        p.report(Some(CEILING));
        assert_eq!(p.desired_bps(), 0);
    }

    #[test]
    fn a_raised_ceiling_is_probed_for_at_once() {
        let mut p = held();
        p.set_ceiling(CEILING);
        assert_eq!(p.desired_bps(), 0, "the same again is not a raise");
        p.set_ceiling(67_000_000);
        assert_eq!(p.desired_bps(), 67_000_000);

        // The room left below 95% is for estimates that fall, not for ceilings that rise.
        let mut p = held();
        let raised = CEILING / 100 * 108;
        p.set_ceiling(raised);
        assert_eq!(p.desired_bps(), raised);

        // An estimate that covers the raised ceiling too leaves nothing to find out.
        let mut p = held();
        p.report(Some(100_000_000));
        p.set_ceiling(67_000_000);
        assert_eq!(p.desired_bps(), 0);
    }

    #[test]
    fn probing_stops_only_once_connected_and_started_up() {
        let now = Instant::now();
        let candidate = Candidate::host("127.0.0.1:9".parse().unwrap(), "udp").unwrap();
        let (mut session, _) =
            Session::offer(&TransportConfig::default(), &[candidate], now).unwrap();
        session.set_max_bitrate(CEILING);
        let report = |session: &mut Session| {
            session.translate(Event::PeerStats(str0m::stats::PeerStats {
                peer_bytes_rx: 0,
                peer_bytes_tx: 0,
                bytes_rx: 0,
                bytes_tx: 0,
                timestamp: now,
                bwe_tx: Some(Bitrate::bps(CEILING)),
                egress_loss_fraction: None,
                ingress_loss_fraction: None,
                rtt: None,
                selected_candidate_pair: None,
            }));
            session.probing.desired_bps()
        };
        for _ in 0..10 {
            assert_eq!(report(&mut session), CEILING, "not connected yet");
        }
        session.translate(Event::Connected);
        for _ in 1..STARTUP_REPORTS {
            assert_eq!(report(&mut session), CEILING, "start-up probes");
            // Nor may a ceiling set meanwhile stop them.
            session.set_max_bitrate(CEILING);
            assert_eq!(session.probing.desired_bps(), CEILING);
        }
        assert_eq!(report(&mut session), 0);
        session.set_max_bitrate(2 * CEILING);
        assert_eq!(session.probing.desired_bps(), 2 * CEILING);
    }

    #[test]
    fn only_a_keyframe_follows_a_gap() {
        assert!(!follows(None, &frame(0, false)));
        assert!(follows(None, &frame(0, true)));
        assert!(follows(Some(5), &frame(5, false)));
        assert!(!follows(Some(5), &frame(6, false)));
        assert!(follows(Some(5), &frame(9, true)));
        // A new encoder session starts over at 0 with a keyframe.
        assert!(follows(Some(500), &frame(0, true)));
    }

    #[test]
    fn a_frame_built_without_the_gap_follows_it() {
        let repair = |index, from| EncodedFrame {
            recovers_from: Some(from),
            ..frame(index, false)
        };
        assert!(follows(Some(5), &repair(8, 5)));
        assert!(follows(Some(5), &repair(8, 3)));
        assert!(!follows(Some(5), &repair(8, 6)));
        assert!(!follows(None, &repair(8, 0)));
    }

    /// The sink fires, at least one packet reaches it before `Connected`, and replaying the packets
    /// to the client in the order the sink saw them completes the handshake.
    #[test]
    fn poll_hands_packets_to_the_sink_before_connecting() {
        use str0m::change::SdpOffer;

        let host: SocketAddr = "127.0.0.1:10000".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:10001".parse().unwrap();
        let t0 = Instant::now();
        let (mut session, offer) = Session::offer(
            &TransportConfig::default(),
            &[Candidate::host(host, "udp").unwrap()],
            t0,
        )
        .unwrap();
        let mut client = Rtc::builder().build(t0);
        client.add_local_candidate(Candidate::host(peer, "udp").unwrap());
        let answer = client
            .sdp_api()
            .accept_offer(SdpOffer::from_sdp_string(&offer).unwrap())
            .unwrap();
        session.accept_answer(&answer.to_sdp_string()).unwrap();

        let mut sent_before_connected = 0;
        let mut connected = false;
        for _ in 0..200 {
            let mut to_session = Vec::new();
            while let Ok(out) = client.poll_output() {
                match out {
                    Output::Transmit(t) => to_session.push(t.contents.to_vec()),
                    Output::Event(_) => {}
                    Output::Timeout(_) => break,
                }
            }
            for p in to_session {
                session.receive(Instant::now(), Protocol::Udp, peer, host, &p);
            }
            let mut to_client = Vec::new();
            session.poll(|step| match step {
                Step::Transmit { data, .. } => {
                    if !connected {
                        sent_before_connected += 1;
                    }
                    to_client.push(data.to_vec());
                }
                Step::Event(TransportEvent::Connected) => {
                    connected = true;
                }
                Step::Event(_) => {}
            });
            for p in to_client {
                let contents = p.as_slice().try_into().unwrap();
                client
                    .handle_input(Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source: host,
                            destination: peer,
                            contents,
                        },
                    ))
                    .unwrap();
            }
            if connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
            client.handle_input(Input::Timeout(Instant::now())).unwrap();
        }
        assert!(connected, "the handshake never completed");

        assert!(
            sent_before_connected > 0,
            "Connected came with no packets before it"
        );
    }
}
