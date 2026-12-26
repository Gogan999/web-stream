//! The host as two processes, for the Windows service: everything that parses what comes off the
//! network in a network process that runs with almost no rights ([`serve_network`]), and capture,
//! encoding, input, audio and the cursor in a SYSTEM one ([`serve_media`]).

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{mpsc, oneshot, watch};
use ws_proto::{
    AudioDirection, AudioPacket, DisplayId, EncodedFrame, VideoCodec, channels, mono_now,
};
use ws_signaling::Notice;
use ws_transport::{LANES, RemoteCmd, Transport, TransportEvent, TransportStats, Trouble};

use crate::files::FileCommand;
use crate::footprint;
use crate::media;
use crate::options::ServeOptions;
use crate::serve::{self, Command, Event, Network};

/// The largest frame the network side accepts: well above any keyframe.
const MAX_UP: usize = 64 << 20;
/// The largest frame the media side accepts from the network process.
const MAX_DOWN: usize = 4 << 20;
/// Frames read but not yet handled.
const READ_QUEUE: usize = 256;
/// Buffer size for each direction of the bridge pipe.
const PIPE_BUFFER: usize = 64 * 1024;
/// The longest the network side goes without checking the state of a connection.
const STATE_POLL: Duration = Duration::from_millis(200);
/// The least time between `State` messages sent.
const BACKLOG_SPACING: Duration = Duration::from_millis(5);
/// A backlog change smaller than this isn't worth a message.
const BACKLOG_STEP: Duration = Duration::from_millis(1);
/// Video and game audio waiting for the network process past this are dropped.
const MAX_QUEUED: usize = 8 << 20;

/// From the media side to the network side.
#[derive(Debug, Serialize, Deserialize)]
enum Up {
    /// The payload is the bitstream.
    Video {
        lane: u8,
        display: DisplayId,
        codec: VideoCodec,
        frame_index: u64,
        keyframe: bool,
        recovers_from: Option<u64>,
        capture_age_us: u64,
        /// How long ago the frame went into the encoder.
        #[serde(default)]
        encode_start_age_us: Option<u64>,
        encode_age_us: u64,
        width: u32,
        height: u32,
    },
    /// Game audio; the payload is one Opus packet.
    Audio {
        sequence: u64,
        capture_age_us: u64,
        /// The same time on the media process's clock, for [`SampleClock`]. `None` from an older
        /// build.
        #[serde(default)]
        capture_us: Option<u64>,
        /// When the media process sent this, on its own clock. `None` like `capture_us`.
        #[serde(default)]
        sent_us: Option<u64>,
        sample_rate: u32,
        channels: u8,
    },
    /// The payload is the message; answered with [`Down::DataSent`].
    Data {
        id: u64,
        channel: String,
        binary: bool,
    },
    MaxBitrate(u64),
    VideoSink(u8, bool),
    Pairing(PairingCommand),
}

/// Console commands the network side carries out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PairingCommand {
    Open,
    DropSession,
    UnpairAll,
}

/// From the network side to the media side.
#[derive(Debug, Serialize, Deserialize)]
enum Down {
    Transport(Report),
    State {
        connected: bool,
        backlog_us: [u64; LANES],
    },
    DataSent {
        id: u64,
        result: Result<bool, SendError>,
    },
    Codecs(Option<Vec<VideoCodec>>),
    Peer(media::Peer),
    Started {
        port: u16,
        ips: Vec<IpAddr>,
        fingerprint: String,
        self_signed: bool,
        web_root: Option<PathBuf>,
        data_dir: PathBuf,
    },
    PairingOpened {
        link: String,
        /// Seconds the window lasts; absent from a build that predates it.
        #[serde(default)]
        remaining_secs: Option<u64>,
    },
    UnpairedAll,
    Notice(Notice),
    Error(String),
}

/// A [`TransportEvent`], as it crosses.
#[derive(Debug, Serialize, Deserialize)]
enum Report {
    Connected,
    Disconnected,
    KeyframeNeeded(u8),
    FramesLost(u8, u64),
    TargetBitrate(u64),
    ChannelOpen(String),
    ChannelClosed(String),
    ChannelLow(String),
    /// The payload is the message.
    Data {
        channel: String,
        binary: bool,
    },
    /// An input channel message (the payload), for the input sink.
    Input,
    /// One Opus packet from the browser mic (the payload).
    Mic {
        sequence: u64,
        capture_time: u64,
        sample_rate: u32,
        channels: u8,
    },
    Stats {
        rtt_us: Option<u64>,
        egress_loss: Option<f32>,
        bwe: Option<u64>,
        bytes_tx: u64,
        trouble: [u32; 5],
        /// Absent from an older service, which never sends audio twice.
        #[serde(default)]
        redundant_audio: bool,
        /// Absent from an older service.
        #[serde(default)]
        over_tcp: Option<bool>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
enum SendError {
    NoSession,
    UnknownChannel(String),
    ChannelNotOpen(String),
    Stopped,
    Other(String),
}

impl From<ws_transport::Error> for SendError {
    fn from(e: ws_transport::Error) -> Self {
        match e {
            ws_transport::Error::NoSession => Self::NoSession,
            ws_transport::Error::UnknownChannel(c) => Self::UnknownChannel(c),
            ws_transport::Error::ChannelNotOpen(c) => Self::ChannelNotOpen(c),
            ws_transport::Error::Stopped => Self::Stopped,
            e => Self::Other(e.to_string()),
        }
    }
}

impl From<SendError> for ws_transport::Error {
    fn from(e: SendError) -> Self {
        match e {
            SendError::NoSession => Self::NoSession,
            SendError::UnknownChannel(c) => Self::UnknownChannel(c),
            SendError::ChannelNotOpen(c) => Self::ChannelNotOpen(c),
            SendError::Stopped => Self::Stopped,
            SendError::Other(m) => Self::Negotiation(m),
        }
    }
}

/// One frame, ready to write: the length, header length and header in one buffer, and the payload
/// kept apart.
struct Frame {
    head: Vec<u8>,
    payload: Box<dyn AsRef<[u8]> + Send>,
}

impl Frame {
    /// Bytes on the wire.
    fn len(&self) -> usize {
        self.head.len() + self.payload.as_ref().as_ref().len()
    }
}

/// The wire form is `[u32 len][u32 header_len][header][payload]`, little endian, where `len` counts
/// everything after itself.
fn frame<H: Serialize>(header: &H, payload: impl AsRef<[u8]> + Send + 'static) -> Frame {
    let header = serde_json::to_vec(header).expect("bridge messages serialize");
    let len = 4 + header.len() + payload.as_ref().len();
    let mut head = Vec::with_capacity(8 + header.len());
    head.extend_from_slice(&(len as u32).to_le_bytes());
    head.extend_from_slice(&(header.len() as u32).to_le_bytes());
    head.extend_from_slice(&header);
    Frame {
        head,
        payload: Box::new(payload),
    }
}

/// The next frame's header and payload; `None` at a clean end of stream.
async fn read_frame<H: DeserializeOwned>(
    read: &mut (impl AsyncRead + Unpin),
    max: usize,
) -> anyhow::Result<Option<(H, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match read.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if !(4..=max).contains(&len) {
        anyhow::bail!("bad frame length {len}");
    }
    let mut header_len = [0u8; 4];
    read.read_exact(&mut header_len).await?;
    let header_len = u32::from_le_bytes(header_len) as usize;
    if header_len > len - 4 {
        anyhow::bail!("bad header length {header_len}");
    }
    let mut header = vec![0u8; header_len];
    read.read_exact(&mut header).await?;
    let header = serde_json::from_slice(&header).context("bad header")?;
    let mut payload = vec![0u8; len - 4 - header_len];
    read.read_exact(&mut payload).await?;
    Ok(Some((header, payload)))
}

/// Reads frames of up to `max` bytes into a channel until the stream ends or breaks; the channel
/// then closes.
fn spawn_reader<H: DeserializeOwned + Send + 'static>(
    read: impl AsyncRead + Unpin + Send + 'static,
    max: usize,
) -> mpsc::Receiver<(H, Vec<u8>)> {
    let (tx, rx) = mpsc::channel(READ_QUEUE);
    let mut read = BufReader::with_capacity(PIPE_BUFFER, read);
    tokio::spawn(async move {
        loop {
            match read_frame(&mut read, max).await {
                Ok(Some(msg)) => {
                    if tx.send(msg).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(e) => return tracing::warn!("bridge: {e:#}"),
            }
        }
    });
    rx
}

/// Frames waiting to be written, and how many bytes they hold.
#[derive(Clone)]
struct Out {
    tx: mpsc::UnboundedSender<Frame>,
    queued: Arc<AtomicUsize>,
}

impl Out {
    fn send(&self, frame: Frame) {
        let len = frame.len();
        self.queued.fetch_add(len, Ordering::Relaxed);
        if self.tx.send(frame).is_err() {
            self.queued.fetch_sub(len, Ordering::Relaxed);
        }
    }

    /// Bytes not yet written.
    fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }
}

/// Writes queued frames until the queue closes or the stream breaks.
fn spawn_writer(
    write: impl AsyncWrite + Unpin + Send + 'static,
) -> (Out, tokio::task::JoinHandle<()>) {
    let mut write = BufWriter::with_capacity(PIPE_BUFFER, write);
    let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
    let queued = Arc::new(AtomicUsize::new(0));
    let out = Out {
        tx,
        queued: queued.clone(),
    };
    let task = tokio::spawn(async move {
        while let Some(mut frame) = rx.recv().await {
            loop {
                let mut result = write.write_all(&frame.head).await;
                let payload = frame.payload.as_ref().as_ref();
                if result.is_ok() && !payload.is_empty() {
                    result = write.write_all(payload).await;
                }
                queued.fetch_sub(frame.len(), Ordering::Relaxed);
                if let Err(e) = result {
                    return tracing::debug!("bridge: {e}");
                }
                match rx.try_recv() {
                    Ok(next) => frame = next,
                    Err(_) => break,
                }
            }
            if let Err(e) = write.flush().await {
                return tracing::debug!("bridge: {e}");
            }
        }
        let _ = write.shutdown().await;
    });
    (out, task)
}

/// How long ago `t` was, on this process's clock.
fn age(t: u64) -> u64 {
    mono_now().saturating_sub(t)
}

/// Puts game audio's capture times on this process's clock.
///
/// The two processes' clocks run at one rate from different starts, so one offset turns the media
/// process's times into this process's. Working it out afresh from each packet's age would add that
/// packet's time in the pipe to its capture time, and so to its RTP timestamp, which has to follow
/// the encoder's sample count: the browser takes a step of 490 samples after 10 ms of sound for a
/// gap. So the first packet's offset is kept, and changed only when a packet shows that it was too
/// late by over [`Self::SLACK`]: that one had been held up.
///
/// The offset comes from when a packet was sent, not from its age: the encoder's sample count may
/// run ahead of the wall clock (a sound card whose clock is fast, buffers read in a burst after a
/// stall), and an age can't say that a capture time is still to come.
#[derive(Debug, Default)]
struct SampleClock {
    /// This process's clock less the media process's, in microseconds.
    offset: Option<i64>,
}

impl SampleClock {
    const SLACK: i64 = 5_000;

    /// `capture_us` on this process's clock, for a packet the media process sent at `sent_us` on
    /// its own and that arrived at `arrived` on this one's.
    fn local(&mut self, capture_us: u64, sent_us: u64, arrived: u64) -> u64 {
        let seen = arrived as i64 - sent_us as i64;
        let offset = match self.offset {
            Some(kept) if seen >= kept - Self::SLACK => kept,
            _ => *self.offset.insert(seen),
        };
        (capture_us as i64 + offset).max(0) as u64
    }
}

/// The time that was `age` ago, on this process's clock.
fn ago(age: u64) -> u64 {
    mono_now().saturating_sub(age)
}

/// The state to send now, if it differs enough from the last one sent: the connection changed, or
/// the backlog moved by at least [`BACKLOG_STEP`].
fn state_change(
    sent: (bool, Backlog),
    connected: bool,
    backlog: Backlog,
) -> Option<(bool, Backlog)> {
    let backlog = if connected {
        backlog
    } else {
        [Duration::ZERO; LANES]
    };
    (connected != sent.0
        || backlog
            .iter()
            .zip(sent.1)
            .any(|(now, before)| now.abs_diff(before) >= BACKLOG_STEP))
    .then_some((connected, backlog))
}

/// How far behind each video stream's send queue is.
type Backlog = [Duration; LANES];

/// What the network side last told the media side, and when.
struct StateReporter {
    sent: (bool, Backlog),
    last_send: Option<tokio::time::Instant>,
    /// A step-sized backlog change arrived inside the spacing and has not been sent.
    held: bool,
}

impl StateReporter {
    fn new() -> Self {
        Self {
            sent: (false, [Duration::ZERO; LANES]),
            last_send: None,
            held: false,
        }
    }

    /// When a held change may be sent, if one is held.
    fn due(&self) -> Option<tokio::time::Instant> {
        self.held.then(|| {
            self.last_send
                .map_or_else(tokio::time::Instant::now, |t| t + BACKLOG_SPACING)
        })
    }

    /// Whether the state can change without anything else waking the network side: only a
    /// connection's can, until the media side has heard that it is gone.
    fn needs_poll(&self, connected: bool) -> bool {
        connected || self.sent.0
    }

    /// Look at the current state; return what to send, if anything.
    fn check(
        &mut self,
        now: tokio::time::Instant,
        connected: bool,
        backlog: Backlog,
        paced: bool,
    ) -> Option<(bool, Backlog)> {
        let Some(next) = state_change(self.sent, connected, backlog) else {
            self.held = false;
            return None;
        };
        let spaced = self.last_send.is_none_or(|t| now >= t + BACKLOG_SPACING);
        if paced && next.0 == self.sent.0 && !spaced {
            self.held = true;
            return None;
        }
        self.held = false;
        self.sent = next;
        self.last_send = Some(now);
        Some(next)
    }
}

fn micros(d: Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}

/// The network process: serves signaling and runs the real transport, for the media process at the
/// other end of `link`.
pub async fn serve_network(
    opts: ServeOptions,
    link: impl AsyncRead + AsyncWrite + Send + 'static,
) -> anyhow::Result<()> {
    serve_network_with(opts, link, None).await
}

/// [`serve_network`] with an [`Extension`](serve::Extension).
pub async fn serve_network_with(
    opts: ServeOptions,
    link: impl AsyncRead + AsyncWrite + Send + 'static,
    extension: Option<Box<dyn serve::Extension>>,
) -> anyhow::Result<()> {
    let _ = mono_now();
    let (read, write) = tokio::io::split(link);
    let mut incoming = spawn_reader::<Up>(read, MAX_UP);
    let (out, writer) = spawn_writer(write);
    let send = |msg: &Down| {
        out.send(frame(msg, []));
    };

    let mut net = Network::start(&opts, extension).await?;
    let transport = net.transport.clone();
    #[expect(
        clippy::expect_used,
        reason = "a new Network has them, and this is the only take"
    )]
    let mut events = net.transport_events.take().expect("events not taken yet");
    #[expect(
        clippy::expect_used,
        reason = "a new Network has them, and this is the only take"
    )]
    let mut notices = net.notices.take().expect("notices not taken yet");
    let mut codecs = net.codecs.clone();
    let mut peers = net.peers.clone();
    if let Event::Started {
        port,
        ips,
        fingerprint,
        self_signed,
        web_root,
        data_dir,
    } = net.started.clone()
    {
        send(&Down::Started {
            port,
            ips,
            fingerprint,
            self_signed,
            web_root,
            data_dir,
        });
    }
    if opts.pair_at_start {
        pairing(&net, PairingCommand::Open, &send).await;
    }

    let (data_tx, mut data_rx) = mpsc::unbounded_channel::<(u64, String, bool, Vec<u8>)>();
    let data_task = tokio::spawn({
        let transport = transport.clone();
        let out = out.clone();
        async move {
            while let Some((id, channel, binary, data)) = data_rx.recv().await {
                let result = transport
                    .send_data(&channel, binary, data)
                    .await
                    .map_err(SendError::from);
                out.send(frame(&Down::DataSent { id, result }, []));
            }
        }
    });

    let mut transitions = 0u64;
    let mut audio_clock = SampleClock::default();
    let mut reporter = StateReporter::new();
    let report_state = |reporter: &mut StateReporter, paced: bool| {
        let connected = transport.is_connected();
        let backlog = [
            transport.send_backlog(0).get(),
            transport.send_backlog(1).get(),
        ];
        let now = tokio::time::Instant::now();
        if let Some((connected, backlog)) = reporter.check(now, connected, backlog, paced) {
            send(&Down::State {
                connected,
                backlog_us: backlog.map(micros),
            });
        }
    };
    let mut poll = tokio::time::interval(STATE_POLL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // With no browser there is nothing to look at, and five looks a second were most of what this
    // process did all day (GOAL-50 E12). A connection announces itself with an event, which brings
    // the loop round, and by then a tick is overdue: the first look comes at once.
    let always_poll = footprint::wakeups_old();
    ws_diag::diag!("g50_switch", "name=WS_G50_WAKEUPS old={always_poll}");
    let result = loop {
        let hold_end = reporter.due();
        tokio::select! {
            r = &mut net.server_task => break serve::server_stopped(r),
            msg = incoming.recv() => {
                let Some((msg, payload)) = msg else {
                    tracing::info!("the media process is gone; stopping");
                    break Ok(());
                };
                match msg {
                    Up::Video { lane, display, codec, frame_index, keyframe, recovers_from, capture_age_us, encode_start_age_us, encode_age_us, width, height } => {
                        transport.send_video(EncodedFrame {
                            lane,
                            display,
                            codec,
                            frame_index,
                            keyframe,
                            recovers_from,
                            capture_time: ago(capture_age_us),
                            encode_start_time: ago(encode_start_age_us.unwrap_or(capture_age_us)),
                            encode_done_time: ago(encode_age_us),
                            width,
                            height,
                            data: payload.into(),
                        });
                    }
                    Up::Audio { sequence, capture_age_us, capture_us, sent_us, sample_rate, channels } => {
                        let capture_time = match capture_us.zip(sent_us) {
                            Some((capture, sent)) => audio_clock.local(capture, sent, mono_now()),
                            None => ago(capture_age_us),
                        };
                        transport.send_audio(AudioPacket {
                            direction: AudioDirection::Playback,
                            sequence,
                            capture_time,
                            sample_rate,
                            channels,
                            data: payload.into(),
                        });
                    }
                    Up::Data { id, channel, binary } => {
                        let _ = data_tx.send((id, channel, binary, payload));
                    }
                    Up::MaxBitrate(bps) => transport.set_max_bitrate(bps),
                    Up::VideoSink(lane, true) => {
                        let out = out.clone();
                        transport.set_video_sink(lane, Box::new(move |signal| {
                            let report = match signal {
                                ws_transport::VideoSignal::Keyframe => Report::KeyframeNeeded(lane),
                                ws_transport::VideoSignal::FramesLost(from) => Report::FramesLost(lane, from),
                            };
                            out.send(frame(&Down::Transport(report), []));
                        }));
                    }
                    Up::VideoSink(lane, false) => transport.clear_video_sink(lane),
                    Up::Pairing(cmd) => pairing(&net, cmd, &send).await,
                }
            }
            ev = events.recv() => {
                let Some(ev) = ev else { break Err(anyhow::anyhow!("transport stopped")) };
                let transition = matches!(ev, TransportEvent::Connected | TransportEvent::Disconnected);
                let (report, payload) = report(ev);
                out.send(frame(&Down::Transport(report), payload));
                if transition {
                    transitions += 1;
                    let out = out.clone();
                    transport.set_input_sink(
                        Box::new(move |data| {
                            out.send(frame(&Down::Transport(Report::Input), data.to_vec()));
                        }),
                        transitions,
                    );
                }
            }
            _ = poll.tick(), if always_poll || reporter.needs_poll(transport.is_connected()) => {
                report_state(&mut reporter, false);
            }
            () = transport.backlog_changed() => report_state(&mut reporter, true),
            () = tokio::time::sleep_until(hold_end.unwrap_or_else(tokio::time::Instant::now)), if hold_end.is_some() => {
                report_state(&mut reporter, true);
            }
            Ok(()) = codecs.changed() => {
                let accepted = codecs.borrow_and_update().clone();
                send(&Down::Codecs(accepted));
            }
            Ok(()) = peers.changed() => {
                let peer = peers.borrow_and_update().clone();
                send(&Down::Peer(peer));
            }
            Some(notice) = notices.recv() => send(&Down::Notice(notice)),
        }
    };
    net.close().await;
    data_task.abort();
    net.shutdown().await;
    drop(out);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    result
}

async fn pairing(net: &Network, cmd: PairingCommand, send: &impl Fn(&Down)) {
    match cmd {
        PairingCommand::Open => send(&match net.signaling.open_pairing().await {
            Ok(link) => Down::PairingOpened {
                link,
                remaining_secs: Some(crate::serve::PAIRING_WINDOW.as_secs()),
            },
            Err(e) => Down::Error(format!("could not open pairing: {e}")),
        }),
        PairingCommand::DropSession => net.signaling.drop_session().await,
        PairingCommand::UnpairAll => send(&match net.signaling.revoke_all().await {
            Ok(()) => Down::UnpairedAll,
            Err(e) => Down::Error(format!("could not remove paired browsers: {e}")),
        }),
    }
}

/// A transport event as it crosses, and its payload.
fn report(ev: TransportEvent) -> (Report, Vec<u8>) {
    let report = match ev {
        TransportEvent::Connected => Report::Connected,
        TransportEvent::Disconnected => Report::Disconnected,
        TransportEvent::KeyframeNeeded(lane) => Report::KeyframeNeeded(lane),
        TransportEvent::FramesLost(lane, from) => Report::FramesLost(lane, from),
        TransportEvent::TargetBitrate(bps) => Report::TargetBitrate(bps),
        TransportEvent::ChannelOpen(c) => Report::ChannelOpen(c.into()),
        TransportEvent::ChannelClosed(c) => Report::ChannelClosed(c.into()),
        TransportEvent::ChannelLow(c) => Report::ChannelLow(c.into()),
        TransportEvent::Data {
            channel,
            binary,
            data,
        } => {
            return (
                Report::Data {
                    channel: channel.into(),
                    binary,
                },
                data,
            );
        }
        TransportEvent::MicAudio(p) => {
            return (
                Report::Mic {
                    sequence: p.sequence,
                    capture_time: p.capture_time,
                    sample_rate: p.sample_rate,
                    channels: p.channels,
                },
                p.data.to_vec(),
            );
        }
        TransportEvent::Stats(s) => Report::Stats {
            rtt_us: s.rtt.map(micros),
            egress_loss: s.egress_loss,
            bwe: s.bwe,
            bytes_tx: s.bytes_tx,
            trouble: [
                s.trouble.browser_keyframe_requests,
                s.trouble.late_frames,
                s.trouble.lost_frames,
                s.trouble.send_drops,
                s.trouble.recovered,
            ],
            redundant_audio: s.redundant_audio,
            over_tcp: s.over_tcp,
        },
    };
    (report, Vec::new())
}

/// The event a report stands for on the media side; `None` for a channel this host doesn't have.
fn event(report: Report, payload: Vec<u8>) -> Option<TransportEvent> {
    Some(match report {
        Report::Connected => TransportEvent::Connected,
        Report::Disconnected => TransportEvent::Disconnected,
        Report::KeyframeNeeded(lane) => TransportEvent::KeyframeNeeded(lane),
        Report::FramesLost(lane, from) => TransportEvent::FramesLost(lane, from),
        Report::TargetBitrate(bps) => TransportEvent::TargetBitrate(bps),
        Report::ChannelOpen(c) => TransportEvent::ChannelOpen(channels::known(&c)?),
        Report::ChannelClosed(c) => TransportEvent::ChannelClosed(channels::known(&c)?),
        Report::ChannelLow(c) => TransportEvent::ChannelLow(channels::known(&c)?),
        Report::Data { channel, binary } => TransportEvent::Data {
            channel: channels::known(&channel)?,
            binary,
            data: payload,
        },
        Report::Input => TransportEvent::Data {
            channel: channels::INPUT,
            binary: true,
            data: payload,
        },
        Report::Mic {
            sequence,
            capture_time,
            sample_rate,
            channels,
        } => TransportEvent::MicAudio(AudioPacket {
            direction: AudioDirection::Capture,
            sequence,
            capture_time,
            sample_rate,
            channels,
            data: payload.into(),
        }),
        Report::Stats {
            rtt_us,
            egress_loss,
            bwe,
            bytes_tx,
            trouble,
            redundant_audio,
            over_tcp,
        } => TransportEvent::Stats(TransportStats {
            rtt: rtt_us.map(Duration::from_micros),
            egress_loss,
            bwe,
            bytes_tx,
            trouble: Trouble {
                browser_keyframe_requests: trouble[0],
                late_frames: trouble[1],
                lost_frames: trouble[2],
                send_drops: trouble[3],
                recovered: trouble[4],
            },
            redundant_audio,
            over_tcp,
        }),
    })
}

/// The media process: capture, encoding, input, audio and the cursor, for the browser the network
/// process at the other end of `link` connects.
pub async fn serve_media(
    opts: ServeOptions,
    link: impl AsyncRead + AsyncWrite + Send + 'static,
    commands: mpsc::Receiver<Command>,
    events: mpsc::UnboundedSender<Event>,
) -> anyhow::Result<()> {
    let host_events = events.clone();
    bridge_media(link, commands, events, |m| {
        media::run(
            m.transport,
            m.events,
            opts.media,
            m.signaled,
            m.files,
            host_events,
            m.stop,
        )
    })
    .await
}

/// [`serve_media`] with `source` sending on the transport in place of capture, for measuring the
/// bridge itself (`examples/split-audio.rs`). Nothing is captured or injected.
#[doc(hidden)]
pub async fn serve_source<F>(
    link: impl AsyncRead + AsyncWrite + Send + 'static,
    commands: mpsc::Receiver<Command>,
    events: mpsc::UnboundedSender<Event>,
    source: impl FnOnce(Transport, ws_transport::Events) -> F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    bridge_media(link, commands, events, |m| {
        let source = source(m.transport, m.events);
        async move {
            tokio::select! {
                () = source => {}
                _ = m.stop => {}
            }
        }
    })
    .await
}

/// What the media side of the bridge runs with.
struct MediaEnds {
    transport: Transport,
    events: ws_transport::Events,
    signaled: media::Signaled,
    files: mpsc::Receiver<FileCommand>,
    stop: oneshot::Receiver<()>,
}

/// The media side of the bridge: passes on what `run` asks of its transport, and what the network
/// process reports.
async fn bridge_media<F>(
    link: impl AsyncRead + AsyncWrite + Send + 'static,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::UnboundedSender<Event>,
    run: impl FnOnce(MediaEnds) -> F,
) -> anyhow::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (read, write) = tokio::io::split(link);
    let mut incoming = spawn_reader::<Down>(read, MAX_DOWN);
    let (out, writer) = spawn_writer(write);
    let send = |msg: &Up| {
        out.send(frame(msg, []));
    };

    let (transport, transport_events, mut remote) = Transport::remote();
    let (codecs_tx, codecs) = watch::channel(None);
    let (peers_tx, peers) = watch::channel(media::Peer::default());
    let (media_stop, media_stop_rx) = oneshot::channel();
    let (files, files_rx) = mpsc::channel(8);
    let media_task = tokio::spawn(run(MediaEnds {
        transport: transport.clone(),
        events: transport_events,
        signaled: media::Signaled { codecs, peers },
        files: files_rx,
        stop: media_stop_rx,
    }));

    let mut next_id = 0u64;
    let mut replies = std::collections::HashMap::new();
    let result = loop {
        tokio::select! {
            msg = incoming.recv() => {
                let Some((msg, payload)) = msg else {
                    break Err(anyhow::anyhow!("the network process stopped"));
                };
                match msg {
                    Down::Transport(report) => {
                        if let Some(ev) = event(report, payload) {
                            remote.event(ev);
                        }
                    }
                    Down::State { connected, backlog_us } => {
                        remote.set_state(connected, backlog_us.map(Duration::from_micros));
                    }
                    Down::DataSent { id, result } => {
                        if let Some(reply) = replies.remove(&id) {
                            let _: Result<_, _> = oneshot::Sender::send(reply, result.map_err(Into::into));
                        }
                    }
                    Down::Codecs(accepted) => {
                        codecs_tx.send_replace(accepted);
                    }
                    Down::Peer(peer) => {
                        peers_tx.send_replace(peer);
                    }
                    Down::Started { port, ips, fingerprint, self_signed, web_root, data_dir } => {
                        let _ = events.send(Event::Started {
                            port,
                            ips,
                            fingerprint,
                            self_signed,
                            web_root,
                            data_dir,
                        });
                    }
                    Down::PairingOpened { link, remaining_secs } => { let _ = events.send(Event::PairingOpened { link: clean_link(&link), remaining_secs }); }
                    Down::UnpairedAll => { let _ = events.send(Event::UnpairedAll); }
                    Down::Notice(n) => { let _ = events.send(Event::Notice(clean_notice(n))); }
                    Down::Error(e) => { let _ = events.send(Event::Error(format!("network host: {}", clean(&e)))); }
                }
            }
            cmd = remote.next() => match cmd {
                Some(RemoteCmd::Video(_) | RemoteCmd::Audio(_)) if out.queued() > MAX_QUEUED => {
                    tracing::debug!("the network process is behind; dropping media");
                }
                Some(RemoteCmd::Video(f)) => out.send(frame(
                    &Up::Video {
                        lane: f.lane,
                        display: f.display,
                        codec: f.codec,
                        frame_index: f.frame_index,
                        keyframe: f.keyframe,
                        recovers_from: f.recovers_from,
                        capture_age_us: age(f.capture_time),
                        encode_start_age_us: Some(age(f.encode_start_time)),
                        encode_age_us: age(f.encode_done_time),
                        width: f.width,
                        height: f.height,
                    },
                    f.data,
                )),
                Some(RemoteCmd::Audio(p)) => {
                    // The time of capture this needs stays in this process, so it is measured to
                    // here; what is left is the pipe and the network process's queue.
                    ws_diag::audio_latency::handed(p.capture_time, "pipe");
                    out.send(frame(
                        &Up::Audio {
                            sequence: p.sequence,
                            capture_age_us: age(p.capture_time),
                            capture_us: Some(p.capture_time),
                            sent_us: Some(mono_now()),
                            sample_rate: p.sample_rate,
                            channels: p.channels,
                        },
                        p.data,
                    ));
                }
                Some(RemoteCmd::Data { channel, binary, data, reply }) => {
                    next_id += 1;
                    replies.insert(next_id, reply);
                    out.send(frame(&Up::Data { id: next_id, channel, binary }, data));
                }
                Some(RemoteCmd::MaxBitrate(bps)) => send(&Up::MaxBitrate(bps)),
                Some(RemoteCmd::VideoSink(lane, set)) => send(&Up::VideoSink(lane, set)),
                None => break Ok(()),
            },
            cmd = commands.recv() => match cmd {
                Some(Command::OpenPairing) => send(&Up::Pairing(PairingCommand::Open)),
                Some(Command::DropSession) => send(&Up::Pairing(PairingCommand::DropSession)),
                Some(Command::UnpairAll) => send(&Up::Pairing(PairingCommand::UnpairAll)),
                Some(Command::ShareFiles(paths)) => {
                    let _ = files.send(FileCommand::Share(paths)).await;
                }
                Some(Command::StopSharing(id)) => {
                    let _ = files.send(FileCommand::Stop(id)).await;
                }
                Some(Command::Quit) | None => break Ok(()),
            },
        }
    };
    let _ = media_stop.send(());
    let _ = media_task.await;
    drop(remote);
    drop(transport);
    drop(out);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
    result
}

/// Text from the network process, fit for the administrator's console: no control or invisible
/// characters, and not too long.
fn clean_link(link: &str) -> String {
    link.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect()
}

fn clean(text: &str) -> String {
    const MAX: usize = 300;
    let mut out: String = text
        .chars()
        .filter(|c| ws_proto::names::printable(*c))
        .take(MAX)
        .collect();
    if text.chars().count() > MAX {
        out.push('…');
    }
    out
}

fn clean_notice(n: Notice) -> Notice {
    match n {
        Notice::PairingCode {
            code,
            device_name,
            expires_in_secs,
        } => Notice::PairingCode {
            code: clean(&code),
            device_name: clean(&device_name),
            expires_in_secs,
        },
        Notice::Paired { device_name } => Notice::Paired {
            device_name: clean(&device_name),
        },
        Notice::SessionStarted { device_name } => Notice::SessionStarted {
            device_name: clean(&device_name),
        },
        Notice::SessionEnded { device_name } => Notice::SessionEnded {
            device_name: clean(&device_name),
        },
        Notice::Tunnel { url } => Notice::Tunnel {
            url: url.map(|u| clean(&u)),
        },
        Notice::Warning(w) => Notice::Warning(format!("network host: {}", clean(&w))),
        n @ (Notice::PairingFailed { .. } | Notice::PairingLocked) => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pairing_opened_from_an_older_build_has_no_remaining_time() {
        let old = r#"{"PairingOpened":{"link":"secret"}}"#;
        let Down::PairingOpened {
            link,
            remaining_secs,
        } = serde_json::from_str(old).unwrap()
        else {
            panic!("not PairingOpened");
        };
        assert_eq!(link, "secret");
        assert_eq!(remaining_secs, None);
    }

    #[test]
    fn a_session_from_an_older_service_has_picture_and_sound() {
        let peer = |json: &str| match serde_json::from_str(json).unwrap() {
            Down::Peer(peer) => peer,
            _ => panic!("not Peer"),
        };
        let old = peer(r#"{"Peer":{"count":3,"device":"ab"}}"#);
        assert!(!old.live && !old.no_media);
        let old = peer(r#"{"Peer":{"count":3,"device":"ab","live":true}}"#);
        assert!(old.live && !old.no_media);
        assert_eq!(
            serde_json::to_string(&Down::Peer(trackpad())).unwrap(),
            r#"{"Peer":{"count":3,"device":"ab","live":true,"no_media":true}}"#
        );
    }

    fn trackpad() -> media::Peer {
        media::Peer {
            count: 3,
            device: "ab".into(),
            live: true,
            no_media: true,
        }
    }

    #[tokio::test]
    async fn media_hears_of_a_session_without_picture_and_sound() {
        let (mut network, link) = tokio::io::duplex(1 << 10);
        let (_commands, commands_rx) = mpsc::channel(1);
        let (events, _events_rx) = mpsc::unbounded_channel();
        let (heard_tx, heard) = oneshot::channel();
        let bridge = tokio::spawn(bridge_media(link, commands_rx, events, |m| async move {
            let mut peers = m.signaled.peers;
            peers.changed().await.unwrap();
            let _ = heard_tx.send(peers.borrow().clone());
        }));
        let f = frame(&Down::Peer(trackpad()), []);
        network.write_all(&wire(&f)).await.unwrap();
        assert_eq!(heard.await.unwrap(), trackpad());
        drop(network);
        // It ends as when the network process is gone.
        assert!(bridge.await.unwrap().is_err());
    }

    #[test]
    fn stats_from_an_older_service_mean_audio_goes_once() {
        let old = r#"{"Stats":{"rtt_us":null,"egress_loss":0.1,"bwe":9000000,"bytes_tx":7,"trouble":[0,0,0,0,0]}}"#;
        let report: Report = serde_json::from_str(old).unwrap();
        let Some(TransportEvent::Stats(stats)) = event(report, Vec::new()) else {
            panic!("not Stats");
        };
        assert!(!stats.redundant_audio);
        assert_eq!(stats.bytes_tx, 7);
    }

    #[test]
    fn audio_keeps_its_sample_clock_across_the_bridge() {
        // The media process's clock is 7 s behind; packets spend 60 us to 3 ms in the pipe.
        const APART: u64 = 7_000_000;
        let mut clock = SampleClock::default();
        let transit = [260, 60, 900, 3000, 75, 60, 2000];
        // Two 10 ms steps, a DTX gap, then 10 ms steps again.
        let captured = [0, 10_000, 20_000, 420_000, 430_000, 440_000, 450_000].map(|t| 50_000 + t);
        let local: Vec<_> = captured
            .iter()
            .zip(transit)
            // Sent 10 ms after the first sample was captured.
            .map(|(&t, transit)| clock.local(t, t + 10_000, t + 10_000 + APART + transit))
            .collect();
        for (l, c) in local.windows(2).zip(captured.windows(2)) {
            assert_eq!(l[1] - l[0], c[1] - c[0]);
        }
        assert_eq!(local[0], captured[0] + APART + 260);
    }

    #[test]
    fn a_first_audio_packet_held_up_does_not_set_the_clock_for_good() {
        let mut clock = SampleClock::default();
        assert_eq!(clock.local(1_000, 1_000, 501_000), 501_000);
        assert_eq!(clock.local(11_000, 11_000, 411_100), 411_100);
        assert_eq!(clock.local(21_000, 21_000, 421_900), 421_100);
    }

    #[test]
    fn audio_steps_by_whole_frames_on_the_rtp_clock() {
        // As the transport turns microseconds into 48 kHz.
        let rtp = |us: u64| us * 48 / 1000;
        for frame_us in [2_500, 5_000, 10_000, 20_000] {
            for start in 0..125 {
                let mut clock = SampleClock::default();
                let times: Vec<_> = (0..50)
                    .map(|i| start + i * frame_us)
                    .map(|t| rtp(clock.local(t, t, t + 7_000_000 + 60 + t % 977)))
                    .collect();
                assert!(times.windows(2).all(|w| w[1] - w[0] == rtp(frame_us)));
            }
        }
    }

    #[test]
    fn audio_ahead_of_the_wall_clock_keeps_its_sample_clock() {
        const APART: u64 = 7_000_000;
        let mut clock = SampleClock::default();
        let mut last = None;
        // Each 10 ms frame leaves after 9.9 ms, so capture times pass the wall clock after the
        // first 100 frames and are 90 ms ahead of it at the end.
        for i in 0..1000 {
            let (capture, sent) = (50_000 + i * 10_000, 60_000 + i * 9_900);
            let local = clock.local(capture, sent, sent + APART + 60 + i % 7 * 100);
            if let Some(last) = last {
                assert_eq!(local - last, 10_000, "frame {i}");
            }
            last = Some(local);
        }
        // A burst read at one moment after a stall, stamped on the sample count.
        let sent = 60_000 + 1000 * 9_900 + 200_000;
        let burst: Vec<_> = (0..10)
            .map(|i| clock.local(sent - 10_000 + i * 10_000, sent, sent + APART + 60 + i * 20))
            .collect();
        assert!(burst.windows(2).all(|w| w[1] - w[0] == 10_000), "{burst:?}");
    }

    #[test]
    fn audio_from_an_older_build_has_no_capture_time_of_its_own() {
        let old =
            r#"{"Audio":{"sequence":1,"capture_age_us":20,"sample_rate":48000,"channels":2}}"#;
        let Up::Audio {
            capture_us,
            sent_us,
            ..
        } = serde_json::from_str(old).unwrap()
        else {
            panic!("not Audio");
        };
        assert_eq!((capture_us, sent_us), (None, None));
    }

    #[test]
    fn the_encode_start_crosses_the_bridge() {
        let up = Up::Video {
            lane: 0,
            display: DisplayId(0),
            codec: VideoCodec::H264,
            frame_index: 1,
            keyframe: false,
            recovers_from: None,
            capture_age_us: 300_000,
            encode_start_age_us: Some(100_000),
            encode_age_us: 96_000,
            width: 1920,
            height: 1080,
        };
        let json = serde_json::to_string(&up).unwrap();
        let Up::Video {
            encode_start_age_us,
            ..
        } = serde_json::from_str(&json).unwrap()
        else {
            panic!("not Video");
        };
        assert_eq!(encode_start_age_us, Some(100_000));
        let old = json.replace(r#""encode_start_age_us":100000,"#, "");
        assert_ne!(old, json);
        let Up::Video {
            encode_start_age_us,
            ..
        } = serde_json::from_str(&old).unwrap()
        else {
            panic!("not Video");
        };
        assert_eq!(encode_start_age_us, None);
    }

    #[test]
    fn backlog_sends_are_spaced_and_never_stale() {
        use tokio::time::Instant;
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let b = |d: Duration| [d, Duration::ZERO];
        let mut r = StateReporter::new();
        assert_eq!(r.check(t0, true, b(ms(0)), true), Some((true, b(ms(0)))));
        let t1 = t0 + ms(100);
        assert_eq!(r.check(t1, true, b(ms(10)), true), Some((true, b(ms(10)))));
        assert_eq!(r.check(t1 + ms(1), true, b(ms(20)), true), None);
        assert_eq!(r.due(), Some(t1 + BACKLOG_SPACING));
        assert_eq!(r.check(t1 + ms(2), true, b(ms(30)), true), None);
        assert_eq!(
            r.check(t1 + BACKLOG_SPACING, true, b(ms(40)), true),
            Some((true, b(ms(40))))
        );
        assert_eq!(r.due(), None);
        let t2 = t1 + ms(50);
        assert_eq!(r.check(t2, true, b(ms(60)), true), Some((true, b(ms(60)))));
        assert_eq!(r.check(t2 + ms(1), true, b(ms(70)), true), None);
        assert_eq!(r.check(t2 + BACKLOG_SPACING, true, b(ms(60)), true), None);
        assert_eq!(r.due(), None);
        assert_eq!(
            r.check(t2 + BACKLOG_SPACING + ms(1), true, b(ms(70)), true),
            Some((true, b(ms(70))))
        );
        assert_eq!(
            r.check(t2 + BACKLOG_SPACING + ms(2), false, b(ms(70)), true),
            Some((false, [Duration::ZERO; LANES]))
        );
    }

    #[test]
    fn the_state_is_polled_only_around_a_connection() {
        let now = tokio::time::Instant::now();
        let none = [Duration::ZERO; LANES];
        let mut r = StateReporter::new();
        assert!(!r.needs_poll(false), "nobody has connected");
        assert!(r.needs_poll(true));
        assert_eq!(r.check(now, true, none, false), Some((true, none)));
        assert!(r.needs_poll(false), "the media side still thinks it is up");
        assert_eq!(r.check(now, false, none, false), Some((false, none)));
        assert!(!r.needs_poll(false));
    }

    #[test]
    fn only_a_connection_change_or_a_full_step_is_sent() {
        let base = Duration::from_millis(10);
        let b = |d: Duration| [d, Duration::ZERO];
        let live = (true, b(base));
        assert_eq!(state_change(live, true, b(base)), None);
        assert_eq!(state_change(live, true, b(base + BACKLOG_STEP / 2)), None);
        assert_eq!(state_change(live, true, b(base - BACKLOG_STEP / 2)), None);
        // A full step either way is sent, carrying the new value.
        let up = base + BACKLOG_STEP;
        assert_eq!(state_change(live, true, b(up)), Some((true, b(up))));
        let down = base - BACKLOG_STEP;
        assert_eq!(state_change(live, true, b(down)), Some((true, b(down))));
        assert_eq!(
            state_change(live, false, b(base)),
            Some((false, [Duration::ZERO; LANES]))
        );
        assert_eq!(
            state_change((false, [Duration::ZERO; LANES]), false, b(base)),
            None
        );
    }

    #[test]
    fn the_second_streams_backlog_is_sent_too() {
        let ms = Duration::from_millis;
        let live = (true, [ms(1), ms(1)]);
        assert_eq!(state_change(live, true, [ms(1), ms(1)]), None);
        assert_eq!(
            state_change(live, true, [ms(1), ms(30)]),
            Some((true, [ms(1), ms(30)]))
        );
    }

    /// A frame as `spawn_writer` puts it on the wire.
    fn wire(f: &Frame) -> Vec<u8> {
        let mut out = f.head.clone();
        out.extend_from_slice(f.payload.as_ref().as_ref());
        out
    }

    fn data_msg() -> Up {
        Up::Data {
            id: 7,
            channel: channels::FILE.into(),
            binary: true,
        }
    }

    #[tokio::test]
    async fn frames_have_the_documented_bytes_and_round_trip() {
        let expected: &[u8] = b"\x17\0\0\0\x10\0\0\0{\"MaxBitrate\":5}abc";
        assert_eq!(expected.len(), 4 + 23);
        let f = frame(&Up::MaxBitrate(5), b"abc");
        assert_eq!(wire(&f), expected);
        assert_eq!(f.len(), expected.len());

        let (got, payload) = read_frame::<Up>(&mut std::io::Cursor::new(expected), MAX_DOWN)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(got, Up::MaxBitrate(5)));
        assert_eq!(payload, b"abc");
    }

    #[tokio::test]
    async fn empty_and_large_payloads_round_trip() {
        let (mut a, mut b) = tokio::io::duplex(1 << 10);
        let big: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let writer = {
            let big = big.clone();
            tokio::spawn(async move {
                a.write_all(&wire(&frame(&data_msg(), Vec::new())))
                    .await
                    .unwrap();
                a.write_all(&wire(&frame(&data_msg(), big))).await.unwrap();
            })
        };
        let (_, empty) = read_frame::<Up>(&mut b, MAX_DOWN).await.unwrap().unwrap();
        assert!(empty.is_empty());
        let (_, payload) = read_frame::<Up>(&mut b, MAX_DOWN).await.unwrap().unwrap();
        assert_eq!(payload, big);
        writer.await.unwrap();
    }

    async fn read(bytes: &[u8], max: usize) -> anyhow::Result<Option<(Up, Vec<u8>)>> {
        read_frame::<Up>(&mut std::io::Cursor::new(bytes.to_vec()), max).await
    }

    #[tokio::test]
    async fn bad_frames_are_refused() {
        let err = |r: anyhow::Result<Option<(Up, Vec<u8>)>>| format!("{:#}", r.unwrap_err());
        assert_eq!(
            err(read(&3u32.to_le_bytes(), 100).await),
            "bad frame length 3"
        );
        assert_eq!(
            err(read(&((MAX_DOWN as u32) + 1).to_le_bytes(), MAX_DOWN).await),
            format!("bad frame length {}", MAX_DOWN + 1)
        );
        // A header longer than its frame.
        let mut bytes = 8u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&100u32.to_le_bytes());
        bytes.extend_from_slice(b"{}{}");
        assert_eq!(err(read(&bytes, 100).await), "bad header length 100");
        let mut bytes = 8u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(b"{}{}");
        assert!(err(read(&bytes, 100).await).starts_with("bad header:"));
    }

    #[tokio::test]
    async fn end_of_stream_is_clean_only_between_frames() {
        assert!(read(&[], 100).await.unwrap().is_none());
        // Stopping inside the length itself is the same end of stream.
        assert!(read(&[0, 1], 100).await.unwrap().is_none());
        let bytes = wire(&frame(&data_msg(), b"payload"));
        for cut in [5, 9, bytes.len() - 10, bytes.len() - 1] {
            assert!(read(&bytes[..cut], MAX_DOWN).await.is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn reports_become_the_same_events() {
        let stats = TransportStats {
            rtt: Some(Duration::from_millis(12)),
            egress_loss: Some(0.5),
            bwe: Some(9_000_000),
            bytes_tx: 77,
            trouble: Trouble {
                browser_keyframe_requests: 1,
                late_frames: 2,
                lost_frames: 3,
                send_drops: 4,
                recovered: 5,
            },
            redundant_audio: true,
            over_tcp: Some(true),
        };
        let events = [
            TransportEvent::Connected,
            TransportEvent::FramesLost(0, 9),
            TransportEvent::FramesLost(1, 4),
            TransportEvent::KeyframeNeeded(1),
            TransportEvent::ChannelOpen(channels::FILE),
            TransportEvent::Data {
                channel: channels::CONTROL,
                binary: false,
                data: b"{}".to_vec(),
            },
            TransportEvent::Stats(stats),
        ];
        for ev in events {
            let (report, payload) = report(ev.clone());
            let wire = wire(&frame(&Down::Transport(report), payload));
            let header_len = u32::from_le_bytes(wire[4..8].try_into().unwrap()) as usize;
            let Down::Transport(back) = serde_json::from_slice(&wire[8..8 + header_len]).unwrap()
            else {
                panic!()
            };
            assert_eq!(event(back, wire[8 + header_len..].to_vec()), Some(ev));
        }
        assert_eq!(event(Report::ChannelOpen("other".into()), Vec::new()), None);
    }
}
