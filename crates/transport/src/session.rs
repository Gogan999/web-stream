//! One WebRTC peer connection to the browser, wrapping a str0m `Rtc`.

#[cfg(test)]
mod sim;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::format::Codec;
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::rtp::Extension;
use str0m::stats::PeerStats;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig, RtcError};
use ws_proto::{AudioPacket, EncodedFrame, SILENT_OPUS, SILENT_OPUS_MICROS, VideoCodec, channels};

use crate::probe::{DesiredBitrate, Resends};
use crate::probe_log::{self, Found, ProbeLog};
use crate::recover::{Recover, Report, Restart};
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
/// An Opus packet this long or shorter is a DTX packet: the encoder left the frame out (see
/// `ws_audio::encode`).
const DTX_PACKET_MAX: usize = 2;
/// DTX packets in a row that may go out under RED; the ones after them go out as plain Opus. The
/// encoder starts each DTX run with one more than this, so every run ends with a plain one.
const DTX_UNDER_RED: u32 = 2;
/// Most timeouts [`Session::poll`] runs early before it returns.
const MAX_EARLY_TIMEOUTS: usize = 256;
/// When the file channel drains below this, [`TransportEvent::ChannelLow`].
const FILE_LOW: usize = 16 * 1024;
/// Sent video packets kept for resends: [`TransportConfig::max_resend_age`] of video at 150 Mb/s.
const RTX_CACHE_PACKETS: usize = 4096;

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
    /// Game audio has gone out in this session.
    audio_started: bool,
    redundancy: Redundancy,
    /// The receiver answered with RED.
    red_negotiated: bool,
    /// Overrides [`Redundancy`], for tests and measurements.
    pub force_redundancy: Option<bool>,
    dtx_run: DtxRun,
    /// RTP packets of all streams, resends and probes included, sent since the last stats report.
    rtp_sent: u64,
    /// RTCP came from the browser since the last stats report.
    rtcp_received: bool,
    /// Kept only while diagnostics are on.
    resends: Resends,
    /// What str0m says about its probes, for the log.
    probe_log: ProbeLog,
    channels: HashMap<ChannelId, &'static str>,
    /// Media can flow: DTLS is up and ICE is not disconnected.
    connected: bool,
    dtls_up: bool,
    /// Disconnected has been reported since the last Connected.
    down: bool,
    max_resend_age: Duration,
    max_send_delay: Duration,
    desired: DesiredBitrate,
    recover: Recover,
    /// The raw estimate of the stats report just taken, if the host gets that now.
    raw_target: Option<u64>,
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
        // Starts the clock of the timestamps, if nothing has: the first audio needs room before it.
        let _ = ws_proto::mono_now();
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
            audio_started: false,
            redundancy: Redundancy::default(),
            red_negotiated: false,
            force_redundancy: None,
            dtx_run: DtxRun::default(),
            rtp_sent: 0,
            rtcp_received: false,
            resends: Resends::default(),
            probe_log: ProbeLog::default(),
            channels: chans,
            connected: false,
            dtls_up: false,
            down: false,
            max_resend_age: config.max_resend_age,
            max_send_delay: config.max_send_delay,
            desired: DesiredBitrate::new(config.max_bitrate_bps),
            recover: Recover::new(config.initial_bitrate_bps),
            raw_target: None,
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
                if let Some(ssrc) = tx.rtx() {
                    self.resends.watch(*ssrc);
                }
            }
        }
        self.apply_desired_bitrate();
        Ok(())
    }

    pub fn set_max_bitrate(&mut self, bps: u64) {
        self.desired.set_ceiling(bps);
        self.apply_desired_bitrate();
    }

    /// Tells str0m how much to probe for; see [`DesiredBitrate`].
    fn apply_desired_bitrate(&mut self) {
        if self.pending.is_none() {
            let bps = self.desired.bps();
            self.rtc.bwe().set_desired_bitrate(Bitrate::bps(bps));
        }
    }

    /// See [`Recover::unconfirmed_best`].
    pub fn unconfirmed_best(&self) -> Option<(u64, Instant)> {
        self.recover.unconfirmed_best()
    }

    /// The local ICE ufrag.
    pub fn local_ufrag(&mut self) -> String {
        self.rtc.direct_api().local_ice_credentials().ufrag
    }

    /// Mark the session down; true if that is news.
    pub fn mark_down(&mut self) -> bool {
        self.connected = false;
        if let Some(restart) = self.recover.disconnected() {
            let found = self.probe_log.take_found();
            log_restart(&restart, None, "ended", restart.at.elapsed(), &found);
        }
        !std::mem::replace(&mut self.down, true)
    }

    /// Logs what the probes of the whole connection found, now that it is over.
    pub fn log_end(&mut self) {
        if let Some(line) = self.probe_log.ended() {
            tracing::info!("bandwidth probes, whole connection: {line}");
        }
    }

    /// Hands str0m something. All it has to say about its probes it says while this runs.
    fn handle_input(&mut self, now: Instant, input: Input<'_>) -> Result<(), RtcError> {
        self.probe_log.listen(now, || self.rtc.handle_input(input))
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
        self.rtcp_received |= is_rtcp(data);
        let Ok(contents) = data.try_into() else {
            return;
        };
        let packet = Receive {
            proto,
            source,
            destination,
            contents,
        };
        if let Err(e) = self.handle_input(now, Input::Receive(now, packet)) {
            tracing::debug!("rtc input: {e}");
        }
    }

    pub fn timeout(&mut self, now: Instant) {
        if let Err(e) = self.handle_input(now, Input::Timeout(now)) {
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

    /// Whether it was handed to str0m.
    pub fn write_audio(&mut self, packet: &AudioPacket, now: Instant) -> bool {
        if !self.connected {
            return false;
        }
        // A browser starts to play with whatever has arrived. That is one packet of a live stream, and
        // the next one to be a moment late is heard. It wants more in hand but cannot get there from one
        // packet of 10 ms, which is too short for it to stretch, until it has run dry once. So it gets
        // some silence to start with.
        if !std::mem::replace(&mut self.audio_started, true) {
            // Only sound from before this session was made would be too early on the clock for it.
            if let Some(capture_time) = packet.capture_time.checked_sub(SILENT_OPUS_MICROS) {
                let silence = AudioPacket {
                    capture_time,
                    data: Bytes::from_static(&SILENT_OPUS),
                    ..packet.clone()
                };
                self.write_audio(&silence, now);
            }
        }
        // Under RED str0m splits a frame one byte sooner; such a frame goes out once. It drops the
        // second copy itself when the two do not fit together.
        // The switch applies when str0m payloads the frame, so this relies on the driver draining
        // after every write: two frames queued together would both get the later setting. The silence
        // above is queued with the frame after it, which is fine, as nothing has been lost yet.
        // The later packets of a DTX run go out once too, which makes str0m forget the packet before
        // them; see [`DtxRun`].
        let repeatable = self.dtx_run.allows_red(packet.data.len());
        let wrap = self.redundant_audio() && repeatable && packet.data.len() <= MAX_RED_PRIMARY;
        self.rtc.direct_api().set_red_send(self.audio, wrap);
        let Some(writer) = self.rtc.writer(self.audio) else {
            return false;
        };
        let Some(pt) = writer
            .payload_params()
            .find(|p| p.spec().codec == Codec::Opus)
            .map(|p| p.pt())
        else {
            return false;
        };
        // From the packet's own capture time, so across an Opus DTX gap (no packets for up to
        // 400 ms of silence) the RTP timestamp jumps by the samples left out while the sequence
        // numbers str0m assigns stay consecutive: RFC 7587's DTX, which the browser plays as
        // comfort noise rather than loss. Under RED str0m adds a copy of the packet written before
        // this one, but not to the first packet after a DTX gap ([`DtxRun`]), nor when the offset
        // does not fit RED's 14 bits (over about 341 ms); `tests/audio_dtx.rs` holds both.
        let rtp_time =
            MediaTime::from_micros(packet.capture_time).rebase(Frequency::FORTY_EIGHT_KHZ);
        // str0m sends what is queued in the order of this.
        let age =
            Duration::from_micros(ws_proto::mono_micros(now).saturating_sub(packet.capture_time));
        let wallclock = now.checked_sub(age).unwrap_or(now);
        if let Err(e) = writer.write(pt, wallclock, rtp_time, packet.data.to_vec()) {
            tracing::debug!("audio write: {e}");
            return false;
        }
        true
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
    pub fn poll(&mut self, out: impl FnMut(Step<'_>)) -> Instant {
        self.poll_by(Instant::now, out)
    }

    /// [`Session::poll`] by another clock, for tests.
    pub(crate) fn poll_by(
        &mut self,
        clock: impl Fn() -> Instant,
        mut out: impl FnMut(Step<'_>),
    ) -> Instant {
        let mut early = 0;
        let mut fed: Option<Instant> = None;
        loop {
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    let now = clock();
                    if t > now + TIMER_SLACK
                        || early == MAX_EARLY_TIMEOUTS
                        || fed.is_some_and(|f| t <= f)
                    {
                        return t;
                    }
                    early += 1;
                    let at = t.max(now);
                    fed = Some(at);
                    if let Err(e) = self.handle_input(at, Input::Timeout(at)) {
                        tracing::debug!("rtc timeout: {e}");
                        return t;
                    }
                }
                Ok(Output::Transmit(t)) => {
                    let rtp = is_rtp(&t.contents);
                    self.rtp_sent += u64::from(rtp);
                    if rtp && ws_diag::enabled() {
                        self.resends.sent(&t.contents, clock());
                    }
                    out(Step::Transmit {
                        proto: t.proto,
                        source: t.source,
                        destination: t.destination,
                        data: &t.contents,
                    });
                }
                Ok(Output::Event(e)) => {
                    let ev = self.translate(e);
                    if matches!(ev, Some(TransportEvent::Connected)) {
                        self.probe_log.connected(clock());
                    }
                    // Before the stats it came with, as the events of str0m's own are.
                    if let Some(bps) = self.raw_target.take() {
                        out(Step::Event(TransportEvent::TargetBitrate(bps)));
                    }
                    if let Some(ev) = ev {
                        out(Step::Event(ev));
                    }
                }
                Err(e) => {
                    tracing::warn!("rtc failed: {e}");
                    self.rtc.disconnect();
                    if self.mark_down() {
                        out(Step::Event(TransportEvent::Disconnected));
                    }
                    return clock() + Duration::from_secs(1);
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
                self.recover.connected();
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
                self.recover.connected();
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
                self.probe_log.average(estimate.as_u64());
                // An average that a collapse still weighs on; see [`crate::recover`].
                if !self.recover.takes_average(estimate.as_u64()) {
                    return None;
                }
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
            Event::MediaEgressStats(s) if s.mid == self.audio => {
                // The receiver's own count of audio packets lost, which only audio loss moves;
                // see [`Redundancy::audio_lost`]. It is as fresh as the last RTCP report for the
                // stream: `max_seq` moves when a new one arrives.
                let lost = s.remote.as_ref().map(|r| r.packets_lost);
                ws_diag::diag!(
                    "audio_egress",
                    "nacks={} packets={} bytes={} loss={:?} rtt_ms={:?} lost={:?} max_seq={:?} report={}",
                    s.nacks,
                    s.packets,
                    s.bytes,
                    s.loss,
                    s.rtt.map(|r| r.as_millis()),
                    lost,
                    s.remote.as_ref().map(|r| *r.maximum_sequence_number),
                    self.redundancy.reports()
                );
                let was = self.redundant_audio();
                self.redundancy.audio_lost(lost);
                self.note_redundancy(was, "audio_lost", None, lost);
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
                data: Bytes::copy_from_slice(&d.data),
            }),
            Event::PeerStats(s) => {
                let bwe = s.bwe_tx.map(|b| b.as_u64());
                self.note_resends(bwe);
                // The start-up probes wait for the keys, so reports before that do not count.
                if self.dtls_up {
                    self.desired.report(bwe, s.bytes_tx, s.timestamp);
                    let start = self.check_estimate(&s);
                    // Before the reset, not after: this also sets str0m's pacing from its estimate,
                    // and the new estimator starts at half of it.
                    self.apply_desired_bitrate();
                    if let Some(start) = start {
                        self.rtc.bwe().reset(Bitrate::bps(start));
                    }
                    self.log_probes(&s);
                }
                let was = self.redundant_audio();
                // Counted here rather than taken from str0m's per-stream totals: those arrive after
                // this event, so they would be a second behind the loss they belong to.
                let sent = std::mem::take(&mut self.rtp_sent);
                self.redundancy.update(s.egress_loss_fraction, sent);
                let on = self.note_redundancy(was, "report", s.egress_loss_fraction, None);
                TransportEvent::Stats(TransportStats {
                    rtt: s.rtt,
                    egress_loss: s.egress_loss_fraction,
                    bwe,
                    bytes_tx: s.bytes_tx,
                    trouble: Default::default(),
                    redundant_audio: on,
                    over_tcp: s
                        .selected_candidate_pair
                        .as_ref()
                        .map(|p| p.protocol != Protocol::Udp),
                })
            }
            _ => return None,
        })
    }

    /// Hands the raw estimate over if it is time for it. Returns where str0m's estimator is to start
    /// over from, in bits per second, if the report calls for that, with the desired bitrate ready for
    /// it; see [`crate::recover`].
    fn check_estimate(&mut self, s: &PeerStats) -> Option<u64> {
        let estimate = s.bwe_tx?.as_u64();
        // Without a connection nothing is sent, and the link's figures are old.
        if !self.connected {
            return None;
        }
        let verdict = self.recover.report(&Report {
            estimate,
            rtt: s.rtt,
            loss: s.egress_loss_fraction,
            packets: self.rtp_sent,
            heard: std::mem::take(&mut self.rtcp_received),
            ceiling: self.desired.ceiling(),
            path: s
                .selected_candidate_pair
                .as_ref()
                .map(|p| (p.protocol, p.remote.addr)),
            now: s.timestamp,
        });
        self.raw_target = verdict.target;
        if let Some(judged) = verdict.judged {
            let found = self.probe_log.take_found();
            let age = s.timestamp.saturating_duration_since(judged.restart.at);
            log_restart(
                &judged.restart,
                Some(judged.estimate),
                judged.result(),
                age,
                &found,
            );
        }
        if let Some(bps) = verdict.slow_down {
            ws_diag::diag!("bwe_blind", "bps={estimate} start_bps={bps}");
            tracing::info!(
                estimate_kbps = estimate / 1000,
                now_kbps = bps / 1000,
                "feedback too late for the bandwidth estimator; sending less"
            );
            self.desired.restart(estimate);
            self.probe_log.reset();
            return Some(bps);
        }
        let restart = verdict.restart?;
        self.desired.restart(restart.best);
        self.probe_log.restarted();
        ws_diag::diag!(
            "bwe_restart",
            "bps={} best_bps={} start_bps={} limit_bps={} rtt_ms={} rtt_min_ms={} loss={:.4} wait_s={}",
            restart.estimate,
            restart.best,
            restart.start_bps(),
            self.desired.bps(),
            restart.rtt.as_millis(),
            restart.rtt_min.as_millis(),
            restart.loss,
            restart.wait.as_secs()
        );
        Some(restart.start_bps())
    }

    /// Takes a stats report into the figures about the probes, and logs those that are due: one line
    /// some seconds after connecting, and one a minute.
    fn log_probes(&mut self, s: &PeerStats) {
        // Without a connection nothing is sent, and the link's figures are old.
        if !self.connected {
            return;
        }
        let lines = self.probe_log.report(&probe_log::Report {
            now: s.timestamp,
            estimate: s.bwe_tx.map(|b| b.as_u64()),
            // Without feedback it is still the last one's.
            rtt: s.rtt.filter(|_| s.egress_loss_fraction.is_some()),
            sent: s.bytes_tx,
            path: s
                .selected_candidate_pair
                .as_ref()
                .map(|p| (p.protocol, p.remote.addr)),
        });
        if let Some(line) = lines.opening {
            tracing::info!("bandwidth probes after connecting: {line}");
        }
        if let Some(line) = lines.minute {
            tracing::info!("bandwidth probes, last minute: {line}");
        }
    }

    /// Logs a change in whether game audio goes out twice, after `cause` updated [`Redundancy`] with
    /// the mixed `loss` or the receiver's audio `lost` count; returns whether it does now.
    fn note_redundancy(
        &self,
        was: bool,
        cause: &str,
        loss: Option<f32>,
        lost: Option<u64>,
    ) -> bool {
        let on = self.redundant_audio();
        if on != was {
            ws_diag::diag!(
                "red",
                "on={on} cause={cause} report={} loss={loss:?} lost={lost:?}",
                self.redundancy.reports()
            );
            tracing::info!(on, ?loss, ?lost, cause, "redundant audio");
        }
        on
    }

    /// Logs what went out on the resend streams since the last stats report, which is where str0m's
    /// probes show, with the estimate `bwe` now and the desired bitrate in force until now.
    fn note_resends(&mut self, bwe: Option<u64>) {
        if let Some(resent) = self.resends.take() {
            let burst = resent.largest;
            ws_diag::diag!(
                "probe",
                "pkts={} bytes={} burst_pkts={} burst_bytes={} burst_ago_ms={} desired_bps={} bwe_bps={bwe:?}",
                resent.packets,
                resent.bytes,
                burst.packets,
                burst.bytes,
                burst.start.elapsed().as_millis(),
                self.desired.bps()
            );
        }
    }

    fn label(&self, id: ChannelId) -> Option<&'static str> {
        self.channels.get(&id).copied()
    }
}

/// The one line in the ordinary log for a restart of str0m's estimator, once its `result` is known;
/// `after` is the estimate then, in bits per second, `age` the time since the restart, and `found`
/// what the new estimator's probes found in it.
fn log_restart(restart: &Restart, after: Option<u64>, result: &str, age: Duration, found: &Found) {
    ws_diag::diag!(
        "bwe_restart_result",
        "result={result} bps={after:?} was_bps={} ms={}",
        restart.estimate,
        age.as_millis()
    );
    tracing::info!(
        estimate_kbps = restart.estimate / 1000,
        best_kbps = restart.best / 1000,
        rtt_ms = restart.rtt.as_millis() as u64,
        rtt_min_ms = restart.rtt_min.as_millis() as u64,
        loss = restart.loss,
        now_kbps = after.map(|bps| bps / 1000),
        result,
        start_kbps = restart.start_bps() / 1000,
        age_ms = age.as_millis() as u64,
        probes = %found.probes(),
        measured = %found.measured(),
        rejected = %found.rejected(),
        highest_kbps = %found.highest_kbps(),
        first_rejection = %found.first_rejection(),
        "bandwidth estimate collapsed on a healthy link; estimator restarted"
    );
}

/// Whether a datagram str0m hands over to send is RTP, rather than RTCP, DTLS or STUN on the same
/// port. RFC 7983 tells RTP and RTCP from the rest by the first byte, RFC 5761 the two apart by the
/// second; neither is encrypted.
fn is_rtp(datagram: &[u8]) -> bool {
    matches!(datagram, [first, second, ..] if first >> 6 == 2 && !(192..=223).contains(second))
}

/// Whether a datagram from the browser is RTCP; see [`is_rtp`].
fn is_rtcp(datagram: &[u8]) -> bool {
    matches!(datagram, [first, second, ..] if first >> 6 == 2 && (192..=223).contains(second))
}

/// The Opus DTX packets handed over in a row, which decides whether the next one may go out under
/// RED (GOAL-50 G-D22).
///
/// str0m puts the packet written just before into each RED packet. After a DTX gap that would be the
/// gap's last DTX packet, up to 400 ms old, and the browser's NetEq takes the copy as the sender
/// going quiet again just as sound returns: it restarts its comfort noise and holds the sound some
/// 30 ms longer. str0m 0.24.1 drops its RED history when a packet goes out with RED switched off
/// (`Media::do_payload` in its `media/mod.rs`), so sending the end of each run as plain Opus leaves
/// the first packet after the gap with nothing to repeat. The first two still go out under RED: they
/// carry a second copy of the last coded frame and of the first DTX packet, which a lossy link may
/// need. When sound cuts a run short before its third packet there was no gap, so the copy it gets
/// is the frame right before it and not stale.
#[derive(Debug, Default)]
struct DtxRun(u32);

impl DtxRun {
    /// Takes the next packet's length; returns whether it may go out under RED.
    fn allows_red(&mut self, len: usize) -> bool {
        self.0 = if len <= DTX_PACKET_MAX {
            self.0.saturating_add(1)
        } else {
            0
        };
        self.0 <= DTX_UNDER_RED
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
    fn the_third_dtx_packet_in_a_row_and_later_ones_stay_out_of_red() {
        let mut run = DtxRun::default();
        // Sound, a DTX run, its refresh frame (3 bytes in silence) and the run after it, sound.
        let lens = [240, 240, 1, 1, 1, 1, 3, 1, 1, 1, 240, 2, 1, 240];
        let red = lens.map(|len| run.allows_red(len));
        assert_eq!(
            red,
            [
                true, true, true, true, false, false, true, true, true, false, true, true, true,
                true
            ]
        );
        // The encoder sends just enough of them for the last to be plain.
        assert_eq!(DTX_UNDER_RED + 1, ws_audio::encode::DTX_LEAD);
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
                session.redundancy.update(Some(0.2), 1000);
            }
            assert_eq!(session.redundant_audio(), takes_red);
        }
    }

    /// The audio stats str0m reports when the receiver has counted `lost` audio packets as lost.
    fn audio_stats(mid: Mid, lost: Option<u64>) -> Event {
        Event::MediaEgressStats(str0m::stats::MediaEgressStats {
            mid,
            rid: None,
            bytes: 1000,
            packets: 100,
            firs: 0,
            plis: 0,
            nacks: 0,
            rtt: None,
            loss: None,
            timestamp: Instant::now(),
            remote: lost.map(|packets_lost| str0m::stats::RemoteIngressStats {
                jitter: 0,
                maximum_sequence_number: 100.into(),
                packets_lost,
            }),
        })
    }

    /// A session whose receiver takes RED, with the shipped redundancy gate.
    fn session_with_red() -> Session {
        let now = Instant::now();
        let address = "127.0.0.1:9".parse().unwrap();
        let candidate = Candidate::host(address, "udp").unwrap();
        let (mut session, offer) =
            Session::offer(&TransportConfig::default(), &[candidate], now).unwrap();
        let mut peer = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, true)
            .build(now);
        let offer = str0m::change::SdpOffer::from_sdp_string(&offer).unwrap();
        let answer = peer.sdp_api().accept_offer(offer).unwrap();
        session.accept_answer(&answer.to_sdp_string()).unwrap();
        session.redundancy = Redundancy::shipped();
        session
    }

    #[test]
    fn by_default_audio_loss_while_the_session_settles_leaves_it_off() {
        let mut session = session_with_red();
        session.translate(audio_stats(session.audio, Some(5)));
        assert!(!session.redundant_audio());
    }

    #[test]
    fn the_receivers_audio_loss_count_reaches_the_gate() {
        let mut session = session_with_red();
        session.redundancy = Redundancy::early();
        let audio = session.audio;
        assert!(session.translate(audio_stats(audio, None)).is_none());
        assert!(session.translate(audio_stats(audio, Some(0))).is_none());
        assert!(!session.redundant_audio(), "a clean link");
        // A video stream's count is not the audio's.
        let video = session.video[0];
        session.translate(audio_stats(video, Some(5)));
        assert!(!session.redundant_audio());
        session.translate(audio_stats(audio, Some(1)));
        assert!(
            session.redundant_audio(),
            "audio loss while the session settles"
        );
    }

    #[test]
    fn the_packets_sent_since_the_last_report_reach_the_gate() {
        let mut session = session_with_red();
        // Only the early gate looks at them.
        session.redundancy = Redundancy::early();
        session.translate(audio_stats(session.audio, Some(1)));
        let mut report = |sent: u64| {
            session.rtp_sent = sent;
            session.translate(Event::PeerStats(str0m::stats::PeerStats {
                peer_bytes_rx: 0,
                peer_bytes_tx: 0,
                bytes_rx: 0,
                bytes_tx: 0,
                timestamp: Instant::now(),
                bwe_tx: None,
                egress_loss_fraction: Some(0.0),
                ingress_loss_fraction: None,
                rtt: None,
                selected_candidate_pair: None,
            }));
            assert_eq!(session.rtp_sent, 0, "counted from this report on");
            session.redundant_audio()
        };
        // Settling, then loss-free reports with too few packets to count, then ones that do.
        for sent in [1000; 8].into_iter().chain([20; 10]).chain([1000; 4]) {
            assert!(report(sent));
        }
        assert!(!report(1000));
    }

    #[test]
    fn once_connected_the_estimate_sizes_the_probes() {
        let mut session = session_with_red();
        let ceiling = TransportConfig::default().max_bitrate_bps;
        session.desired = DesiredBitrate::with_follow(ceiling, true);
        let report = |session: &mut Session| {
            session.translate(Event::PeerStats(str0m::stats::PeerStats {
                peer_bytes_rx: 0,
                peer_bytes_tx: 0,
                bytes_rx: 0,
                bytes_tx: 0,
                timestamp: Instant::now(),
                bwe_tx: Some(Bitrate::mbps(4)),
                egress_loss_fraction: None,
                ingress_loss_fraction: None,
                rtt: None,
                selected_candidate_pair: None,
            }));
            session.desired.bps()
        };
        for _ in 0..10 {
            assert_eq!(report(&mut session), ceiling, "not connected yet");
        }
        session.translate(Event::Connected);
        for _ in 0..3 {
            assert_eq!(report(&mut session), ceiling, "start-up probes");
        }
        assert_eq!(report(&mut session), 3_800_000);
        session.set_max_bitrate(2_000_000);
        assert_eq!(session.desired.bps(), 2_000_000);
    }

    /// A stats report of a healthy link, `second`s after `start`.
    fn healthy_report(start: Instant, second: u64, estimate: u64) -> Event {
        Event::PeerStats(PeerStats {
            peer_bytes_rx: 0,
            peer_bytes_tx: 0,
            bytes_rx: 0,
            bytes_tx: 0,
            timestamp: start + Duration::from_secs(second),
            bwe_tx: Some(Bitrate::bps(estimate)),
            egress_loss_fraction: Some(0.0),
            ingress_loss_fraction: None,
            rtt: Some(Duration::from_millis(50)),
            selected_candidate_pair: None,
        })
    }

    #[test]
    fn a_collapsed_estimate_restarts_the_probes_and_goes_to_the_host_raw() {
        let mut session = session_with_red();
        let ceiling = TransportConfig::default().max_bitrate_bps;
        session.desired = DesiredBitrate::with_follow(ceiling, true);
        session.recover = Recover::with_enabled(10_000_000, true);
        let start = Instant::now();
        let average = |bps| {
            Event::EgressBitrateEstimate(BweKind::Twcc {
                estimate: Bitrate::bps(bps),
                can_probe: true,
            })
        };
        let mut second = 0;
        let mut report = |session: &mut Session, estimate| {
            second += 1;
            session.translate(healthy_report(start, second, estimate));
            (session.raw_target.take(), session.desired.bps())
        };
        for _ in 0..10 {
            report(&mut session, 1_000_000);
        }
        session.translate(Event::Connected);
        for _ in 0..6 {
            assert_eq!(report(&mut session, 20_000_000).0, None);
        }
        assert_eq!(session.desired.bps(), 19_000_000);
        assert!(session.translate(average(20_000_000)).is_some());

        assert_eq!(report(&mut session, 500_000), (Some(500_000), 20_000_000));
        assert!(session.translate(average(3_000_000)).is_none());
        assert_eq!(
            report(&mut session, 18_000_000),
            (Some(18_000_000), 20_000_000)
        );

        // While the connection is down, nothing is restarted or handed over.
        session.mark_down();
        assert_eq!(report(&mut session, 500_000).0, None);
        assert_eq!(session.desired.bps(), 20_000_000);
    }

    #[test]
    fn only_rtp_counts_as_a_packet_sent() {
        // Video, Opus, and RED with the marker bit.
        for payload_type in [96, 0x80 | 96, 111, 63, 0x80 | 63] {
            assert!(is_rtp(&[0x90, payload_type, 0, 1]), "{payload_type}");
        }
        // RTCP sender and receiver reports and transport feedback, then STUN and DTLS.
        for datagram in [[0x80, 200], [0x81, 201], [0x8f, 205], [0, 1], [22, 254]] {
            assert!(!is_rtp(&datagram), "{datagram:?}");
        }
        assert!(!is_rtp(&[]));
        assert!(!is_rtp(&[0x80]));
        for (datagram, rtcp) in [
            (&[0x81, 201][..], true),
            (&[0x8f, 205], true),
            (&[0x90, 111], false),
            (&[0, 1], false),
            (&[0x80], false),
        ] {
            assert_eq!(is_rtcp(datagram), rtcp, "{datagram:?}");
        }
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

    /// Carries what each side has to send to the other once, and returns the session's events.
    fn exchange(
        session: &mut Session,
        host: SocketAddr,
        client: &mut Rtc,
        peer: SocketAddr,
    ) -> Vec<TransportEvent> {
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
        let mut events = Vec::new();
        session.poll(|step| match step {
            Step::Transmit { data, .. } => to_client.push(data.to_vec()),
            Step::Event(ev) => events.push(ev),
        });
        for p in to_client {
            let contents = p.as_slice().try_into().unwrap();
            // A client that has closed may turn packets down.
            let _ = client.handle_input(Input::Receive(
                Instant::now(),
                Receive {
                    proto: Protocol::Udp,
                    source: host,
                    destination: peer,
                    contents,
                },
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
        let _ = client.handle_input(Input::Timeout(Instant::now()));
        events
    }

    /// GOAL-50 E11: a browser that closes its peer connection (the page does when it is closed)
    /// ends the connection as soon as its close arrives, not when ICE gives up on it.
    #[test]
    fn a_browser_that_closes_ends_the_connection_at_once() {
        use str0m::change::SdpOffer;

        let host: SocketAddr = "127.0.0.1:10002".parse().unwrap();
        let peer: SocketAddr = "127.0.0.1:10003".parse().unwrap();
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

        let connected = (0..200).any(|_| {
            exchange(&mut session, host, &mut client, peer)
                .iter()
                .any(|e| matches!(e, TransportEvent::Connected))
        });
        assert!(connected, "the handshake never completed");
        // The client's side of the handshake may end a packet later.
        for _ in 0..10 {
            exchange(&mut session, host, &mut client, peer);
        }
        assert!(session.is_connected());

        client.close().unwrap();
        let closed = Instant::now();
        let mut ended = 0;
        for _ in 0..50 {
            ended += exchange(&mut session, host, &mut client, peer)
                .iter()
                .filter(|e| matches!(e, TransportEvent::Disconnected))
                .count();
        }
        assert_eq!(ended, 1, "one Disconnected");
        assert!(!session.is_connected());
        // Well inside the time ICE takes to notice a peer that went silent.
        assert!(closed.elapsed() < Duration::from_secs(4));
    }
}
