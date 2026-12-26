//! WebRTC transport between the host and the browser.
//!
//! Measurement switch (GOAL-50, G-D24): `WS_G50_START_KBPS=<n>`, read once per process, sets the
//! bandwidth estimate a connection starts from when none is kept from the one before, in place of
//! [`TransportConfig::initial_bitrate_bps`]. A lower start (4 Mb/s was simulated) puts less on a
//! slow link before the first feedback, but slows the climb on every link, so it is not the default
//! until measured. Unset changes nothing, and a kept estimate is used either way. The host starts
//! its encoder from the same figure ([`start_bps`]), so both sides follow the switch.

mod net;
mod probe;
mod probe_log;
mod recover;
mod redundancy;
mod remote;
mod session;
mod timer;

pub use net::{lan_ips, routed_lan_ips};
pub use probe_log::listener as probe_listener;
pub use remote::{Remote, RemoteCmd};

use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use str0m::net::Protocol;
use tokio::sync::{Notify, mpsc, oneshot};
use ws_diag::diag;
use ws_proto::lock::IgnorePoison;
use ws_proto::{AudioPacket, EncodedFrame, SendBacklog, channels, mono_now};

use crate::net::{Net, Packet, SharedFilter};
pub use crate::session::LANES;
use crate::session::{Session, Step, VideoWrite};

/// Frames the encoder may get ahead of the send loop before the oldest is dropped.
const VIDEO_QUEUE: usize = 3;
/// Data channel messages and mic packets waiting for the host app.
const DATA_QUEUE: usize = 1024;
const CMD_QUEUE: usize = 64;
/// A keyframe request is repeated only if no keyframe went out this long after the last one.
const KEYFRAME_RETRY: Duration = Duration::from_millis(300);
/// How long after a host-side drop a frame that skips the gap must go out before a keyframe is
/// asked for instead.
const RECOVERY_WAIT: Duration = Duration::from_millis(150);
/// A new peer connection this soon after the last estimate starts from that estimate rather than
/// from [`TransportConfig::initial_bitrate_bps`].
pub const ESTIMATE_KEPT_FOR: Duration = Duration::from_secs(60);
/// It starts a little under it.
pub const KEPT_ESTIMATE_SHARE: f64 = 0.8;
/// What `WS_G50_START_KBPS` takes: from a link that barely carries video to the default
/// [`TransportConfig::max_bitrate_bps`].
const START_KBPS: std::ops::RangeInclusive<u64> = 100..=50_000;

/// The bandwidth estimate, in bits per second, that a connection starts from when none is kept:
/// `configured` unless the measurement switch `WS_G50_START_KBPS` replaces it (see the crate docs).
pub fn start_bps(configured: u64) -> u64 {
    static SWITCH: OnceLock<Option<u64>> = OnceLock::new();
    SWITCH
        .get_or_init(|| {
            let kbps = start_kbps_from_switch(std::env::var("WS_G50_START_KBPS").ok().as_deref());
            if let Some(kbps) = kbps {
                diag!("g50_switch", "name=WS_G50_START_KBPS kbps={kbps}");
                tracing::info!(kbps, "start bandwidth estimate overridden for measurement");
            }
            kbps.map(|kbps| kbps * 1000)
        })
        .unwrap_or(configured)
}

/// The start estimate the switch asks for, in kb/s; `None` when it is unset, or not a number in
/// [`START_KBPS`], which is ignored with a warning.
fn start_kbps_from_switch(value: Option<&str>) -> Option<u64> {
    let value = value?;
    match value.trim().parse::<u64>() {
        Ok(kbps) if START_KBPS.contains(&kbps) => Some(kbps),
        Ok(_) => {
            tracing::warn!(value, "WS_G50_START_KBPS out of range; ignored");
            None
        }
        Err(_) => {
            tracing::warn!(value, "WS_G50_START_KBPS is not a number; ignored");
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransportConfig {
    /// Local addresses to listen on.
    pub ips: Vec<IpAddr>,
    /// Public addresses that port-forward to the first local address, for access from the internet.
    pub public_ips: Vec<IpAddr>,
    /// UDP port for all media and data.
    pub udp_port: u16,
    /// More UDP ports for the same media, for clients whose network lets only some ports through.
    pub extra_udp_ports: Vec<u16>,
    /// ICE-TCP port, or `None` to disable the TCP fallback.
    pub tcp_port: Option<u16>,
    /// Don't resend packets older than this.
    pub max_resend_age: Duration,
    /// Drop a (non-key) frame instead of queueing it when the oldest unsent video packet has waited
    /// longer than this.
    pub max_send_delay: Duration,
    /// Starting point for bandwidth estimation.
    pub initial_bitrate_bps: u64,
    /// The most the encoder will use; bandwidth estimation probes up to it.
    pub max_bitrate_bps: u64,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            ips: Vec::new(),
            public_ips: Vec::new(),
            udp_port: 8443,
            extra_udp_ports: Vec::new(),
            tcp_port: Some(8444),
            max_resend_age: Duration::from_millis(250),
            max_send_delay: Duration::from_millis(50),
            initial_bitrate_bps: 10_000_000,
            max_bitrate_bps: 50_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransportEvent {
    /// ICE and DTLS are up; media can flow.
    Connected,
    Disconnected,
    /// The browser lost a frame (PLI/FIR) or the transport dropped one: send an IDR or intra
    /// refresh now.
    KeyframeNeeded(u8),
    /// The transport dropped frames from this `frame_index` on; the browser never saw them.
    FramesLost(u8, u64),
    /// Bandwidth estimate, in bits per second; drive the encoder bitrate.
    TargetBitrate(u64),
    ChannelOpen(&'static str),
    ChannelClosed(&'static str),
    /// The channel's send buffer drained; more data can be written.
    ChannelLow(&'static str),
    /// A data channel message, except on the input channels: those go to the [`InputSink`] (see
    /// [`Transport::set_input_sink`]).
    Data {
        channel: &'static str,
        binary: bool,
        data: Vec<u8>,
    },
    /// One Opus packet from the browser microphone.
    MicAudio(AudioPacket),
    Stats(TransportStats),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TransportStats {
    pub rtt: Option<Duration>,
    pub egress_loss: Option<f32>,
    pub bwe: Option<u64>,
    pub bytes_tx: u64,
    /// What went wrong since the last stats.
    pub trouble: Trouble,
    /// Game audio is going out twice: the loss calls for it and the receiver accepts RED.
    pub redundant_audio: bool,
    /// The connection runs over ICE-TCP rather than UDP; `None` while no route is chosen.
    pub over_tcp: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trouble {
    /// Keyframe requests from the browser (PLI/FIR): it lost a packet that no resend repaired.
    pub browser_keyframe_requests: u32,
    pub late_frames: u32,
    /// Frames dropped for another reason.
    pub lost_frames: u32,
    /// Packets the host's socket refused.
    pub send_drops: u32,
    /// Dropped frames the encoder skipped over without a keyframe.
    pub recovered: u32,
}

/// Takes every message on the `input` and `input-motion` channels, called straight from the
/// transport's run loop (see [`Transport::set_input_sink`]).
pub type InputSink = Box<dyn Fn(&[u8]) + Send + Sync>;

/// What the encoder must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSignal {
    Keyframe,
    FramesLost(u64),
}

/// The state of one video stream shared by the handle and the run loop.
#[derive(Default)]
struct Lane {
    /// Frames from the encoder not yet taken by the send loop (at most [`VIDEO_QUEUE`]).
    frames: Mutex<VecDeque<EncodedFrame>>,
    /// When the outstanding keyframe request was made.
    keyframe_asked: Mutex<Option<Instant>>,
    /// The first frame index the browser is missing after a drop, and when it went missing, until a
    /// frame skipping the gap or a keyframe goes out.
    recovering: Mutex<Option<(u64, Instant)>>,
    /// Where keyframe requests and repairs go, if not to `events`.
    video: Mutex<Option<VideoSink>>,
    /// Age of the oldest unsent video packet, for the encoder.
    backlog: SendBacklog,
}

/// Takes [`VideoSignal`]s, called straight from the transport's run loop.
pub type VideoSink = Box<dyn Fn(VideoSignal) + Send + Sync>;

/// The transport's events for the host app, in order.
pub struct Events {
    rx: mpsc::UnboundedReceiver<TransportEvent>,
    queued_data: Arc<AtomicUsize>,
}

impl Events {
    pub async fn recv(&mut self) -> Option<TransportEvent> {
        let ev = self.rx.recv().await?;
        self.took(&ev);
        Some(ev)
    }

    pub fn try_recv(&mut self) -> Result<TransportEvent, mpsc::error::TryRecvError> {
        let ev = self.rx.try_recv()?;
        self.took(&ev);
        Ok(ev)
    }

    fn took(&self, ev: &TransportEvent) {
        if is_data(ev) {
            self.queued_data.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Events that are many and bulky (uploads, mic audio): bounded, dropped when the app is behind.
fn is_data(ev: &TransportEvent) -> bool {
    match ev {
        TransportEvent::Data { channel, .. } => *channel != channels::CONTROL,
        TransportEvent::MicAudio(_) => true,
        _ => false,
    }
}

/// A short name for an event, for logs.
fn event_kind(ev: &TransportEvent) -> &'static str {
    match ev {
        TransportEvent::Data { channel, .. } => channel,
        TransportEvent::MicAudio(_) => "mic_audio",
        _ => "other",
    }
}

/// Input messages kept while no sink is set.
const INPUT_PENDING: usize = 1024;

/// Where input channel messages go.
#[derive(Default)]
struct InputRoute {
    sink: Option<InputSink>,
    /// In arrival order, waiting for a sink.
    pending: VecDeque<Vec<u8>>,
    /// Some of `pending` was dropped.
    overflowed: bool,
    /// Connected and Disconnected events delivered so far.
    transitions: u64,
}

impl InputRoute {
    fn input(&mut self, data: Vec<u8>) {
        match &self.sink {
            Some(sink) => sink(&data),
            None => {
                if self.pending.len() == INPUT_PENDING {
                    self.pending.pop_front();
                    self.overflowed = true;
                }
                self.pending.push_back(data);
            }
        }
    }

    /// The connection came up or went down: what was set up for the last state no longer applies.
    fn reset(&mut self) {
        self.sink = None;
        self.pending.clear();
        self.overflowed = false;
    }
}

/// [`Trouble`], counted as it happens.
#[derive(Default)]
struct TroubleCounts {
    browser_keyframe_requests: AtomicU32,
    late_frames: AtomicU32,
    lost_frames: AtomicU32,
    send_drops: AtomicU32,
    recovered: AtomicU32,
}

impl TroubleCounts {
    fn take(&self) -> Trouble {
        let take = |c: &AtomicU32| c.swap(0, Ordering::Relaxed);
        Trouble {
            browser_keyframe_requests: take(&self.browser_keyframe_requests),
            late_frames: take(&self.late_frames),
            lost_frames: take(&self.lost_frames),
            send_drops: take(&self.send_drops),
            recovered: take(&self.recovered),
        }
    }
}

fn bump(c: &AtomicU32) {
    c.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("negotiation: {0}")]
    Negotiation(String),
    #[error("no session")]
    NoSession,
    #[error("unknown data channel {0}")]
    UnknownChannel(String),
    #[error("data channel {0} is not open")]
    ChannelNotOpen(String),
    #[error("transport stopped")]
    Stopped,
}

enum Cmd {
    Offer(Vec<IpAddr>, oneshot::Sender<Result<String, Error>>),
    Answer(String, oneshot::Sender<Result<(), Error>>),
    Candidate(String),
    Close,
    /// End the run loop and the thread, whatever handles remain.
    Shutdown,
    MaxBitrate(u64),
    /// See [`Transport::force_audio_redundancy`].
    ForceRedundancy(Option<bool>),
    /// A video sink was set (true) or cleared, for the stream `lane`.
    VideoSink(u8, bool),
    Data {
        channel: String,
        binary: bool,
        data: Vec<u8>,
        reply: oneshot::Sender<Result<bool, Error>>,
    },
}

/// State shared by the handle and the run loop.
struct Shared {
    lanes: [Lane; LANES],
    notify: Notify,
    connected: AtomicBool,
    trouble: TroubleCounts,
    audio_drops: AtomicU64,
    events: mpsc::UnboundedSender<TransportEvent>,
    /// Data events sent and not yet taken by [`Events`].
    queued_data: Arc<AtomicUsize>,
    input: Mutex<InputRoute>,
    /// Woken when a lane's backlog changes.
    backlog_changed: Notify,
    /// The next offer starts from the configured estimate.
    forget_estimate: AtomicBool,
    /// Fires once the transport thread has dropped its runtime, and with it every socket.
    exited: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Shared {
    /// Store the backlog and wake the watcher if it moved.
    fn set_backlog(&self, lane: usize, age: Duration) {
        let backlog = &self.lanes[lane].backlog;
        if backlog.get() != age {
            backlog.set(age);
            self.backlog_changed.notify_one();
        }
    }

    fn emit(&self, ev: TransportEvent) {
        let transition = matches!(ev, TransportEvent::Connected | TransportEvent::Disconnected);
        let mut route = transition.then(|| self.input_route());
        let data = is_data(&ev);
        if data && self.queued_data.fetch_add(1, Ordering::Relaxed) >= DATA_QUEUE {
            self.queued_data.fetch_sub(1, Ordering::Relaxed);
            diag!("event_queue_full", "dropped={}", event_kind(&ev));
            tracing::warn!("transport event queue full; dropping a data channel message");
            return;
        }
        match self.events.send(ev) {
            Ok(()) => {
                if let Some(route) = &mut route {
                    route.transitions += 1;
                    route.reset();
                }
            }
            Err(_) if data => {
                self.queued_data.fetch_sub(1, Ordering::Relaxed);
            }
            Err(_) => {}
        }
    }

    /// Hands a keyframe request or repair to the encoder: straight to the video sink if one is set,
    /// else as an event.
    fn signal_video(&self, lane: usize, signal: VideoSignal) {
        let video = self.lanes[lane].video.lock().ignore_poison();
        match &*video {
            Some(sink) => sink(signal),
            None => {
                drop(video);
                self.emit(match signal {
                    VideoSignal::Keyframe => TransportEvent::KeyframeNeeded(lane as u8),
                    VideoSignal::FramesLost(from) => TransportEvent::FramesLost(lane as u8, from),
                });
            }
        }
    }

    fn has_sink(&self, lane: usize) -> bool {
        self.lanes[lane].video.lock().ignore_poison().is_some()
    }

    fn input_route(&self) -> std::sync::MutexGuard<'_, InputRoute> {
        self.input.lock().ignore_poison()
    }

    fn keyframe_needed(&self, lane: usize, cause: &str) {
        let now = Instant::now();
        let mut asked = self.lanes[lane].keyframe_asked.lock().ignore_poison();
        if asked.is_some_and(|t| now.duration_since(t) < KEYFRAME_RETRY) {
            diag!(
                "keyframe_needed",
                "lane={lane} cause={cause} suppressed=true"
            );
            return;
        }
        *asked = Some(now);
        drop(asked);
        diag!(
            "keyframe_needed",
            "lane={lane} cause={cause} suppressed=false"
        );
        self.signal_video(lane, VideoSignal::Keyframe);
    }

    fn keyframe_sent(&self, lane: usize) {
        *self.lanes[lane].keyframe_asked.lock().ignore_poison() = None;
        self.recovered(lane);
    }

    /// `dropped` did not go out, and the browser has every frame before `next`.
    fn frame_dropped(&self, lane: usize, next: Option<u64>, dropped: &EncodedFrame) {
        let Some(from) = next else {
            return self.keyframe_needed(lane, "drop_before_first_keyframe");
        };
        let now = Instant::now();
        let mut recovering = self.lanes[lane].recovering.lock().ignore_poison();
        match *recovering {
            Some((f, since)) if f == from => {
                if now.duration_since(since) >= RECOVERY_WAIT {
                    drop(recovering);
                    self.keyframe_needed(lane, "repair_timed_out");
                } else if dropped.recovers_from.is_some() {
                    // The repair itself was dropped: skip it too.
                    drop(recovering);
                    diag!("frames_lost", "lane={lane} from={from} why=repair_dropped");
                    self.signal_video(lane, VideoSignal::FramesLost(from));
                }
            }
            _ => {
                *recovering = Some((from, now));
                drop(recovering);
                diag!(
                    "frames_lost",
                    "lane={lane} from={from} why=first_drop idx={}",
                    dropped.frame_index
                );
                self.signal_video(lane, VideoSignal::FramesLost(from));
            }
        }
    }

    /// A frame skipping the gap was discarded before it reached the send loop: ask for another.
    fn repair_lost(&self, lane: usize) {
        let recovering = *self.lanes[lane].recovering.lock().ignore_poison();
        if let Some((from, _)) = recovering {
            diag!(
                "frames_lost",
                "lane={lane} from={from} why=repair_lost_in_queue"
            );
            self.signal_video(lane, VideoSignal::FramesLost(from));
        }
    }

    /// A frame went out after a gap without a keyframe, or a keyframe did.
    fn recovered(&self, lane: usize) {
        self.lanes[lane].recovering.lock().ignore_poison().take();
    }

    /// The keyframe answering a request never went out: ask again now rather than after
    /// [`KEYFRAME_RETRY`].
    fn keyframe_lost(&self, lane: usize) {
        self.keyframe_sent(lane);
        self.keyframe_needed(lane, "keyframe_lost");
    }
}

/// Handle to the transport task.
#[derive(Clone)]
pub struct Transport {
    cmds: mpsc::Sender<Cmd>,
    shared: Arc<Shared>,
    audio: mpsc::Sender<AudioPacket>,
}

/// What a run loop holds: the real one ([`Transport::start`]) or a [`Remote`] one.
struct Ends {
    cmds: mpsc::Receiver<Cmd>,
    audio: mpsc::Receiver<AudioPacket>,
    shared: Arc<Shared>,
    /// Dropped once the run loop is gone.
    exit: oneshot::Sender<()>,
}

impl Transport {
    /// Bind the sockets and start the transport on its own thread.
    pub async fn start(config: TransportConfig) -> Result<(Transport, Events), Error> {
        let ips = if config.ips.is_empty() {
            net::lan_ips()
        } else {
            config.ips.clone()
        };
        if ips.is_empty() {
            return Err(Error::Io(std::io::Error::other(
                "no local IPv4 address to listen on",
            )));
        }
        let (transport, events, ends) = Transport::new();
        let Ends {
            cmds: cmd_rx,
            audio: audio_rx,
            shared,
            exit: exit_tx,
        } = ends;

        let (ready_tx, ready_rx) = oneshot::channel();
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("ws-transport".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(Error::Io(e)));
                        return;
                    }
                };
                let _mmcss = timer::Mmcss::enter();
                runtime.block_on(async move {
                    let (pkt_tx, pkt_rx) = mpsc::channel(1024);
                    let filter = SharedFilter::default();
                    let net = match Net::bind(
                        &ips,
                        config.udp_port,
                        &config.extra_udp_ports,
                        config.tcp_port,
                        filter.clone(),
                        pkt_tx,
                    )
                    .await
                    {
                        Ok(net) => net,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.into()));
                            return;
                        }
                    };
                    tracing::info!(udp = ?net.udp_addrs, tcp = ?net.tcp_addrs, "transport listening");
                    let driver = Driver {
                        config,
                        net,
                        filter,
                        confirmed: HashSet::new(),
                        session: None,
                        shared: thread_shared,
                        last_estimate: None,
                        unconfirmed_best: None,
                        first_send: FirstSend::default(),
                        force_redundancy: None,
                        audio_sent: (0, 0),
                    };
                    if ready_tx.send(Ok(())).is_err() {
                        return;
                    }
                    driver.run(cmd_rx, pkt_rx, audio_rx).await;
                });
                drop(runtime);
                let _ = exit_tx.send(());
            })?;
        ready_rx.await.map_err(|_| Error::Stopped)??;
        Ok((transport, events))
    }

    /// A handle, its events, and the ends a run loop drives.
    fn new() -> (Transport, Events, Ends) {
        let (cmds, cmd_rx) = mpsc::channel(CMD_QUEUE);
        let (events_tx, events) = mpsc::unbounded_channel();
        let queued_data = Arc::new(AtomicUsize::new(0));
        let (audio, audio_rx) = mpsc::channel(32);
        let (exit_tx, exit_rx) = oneshot::channel();
        let shared = Arc::new(Shared {
            lanes: Default::default(),
            notify: Notify::new(),
            connected: AtomicBool::new(false),
            trouble: TroubleCounts::default(),
            audio_drops: AtomicU64::new(0),
            events: events_tx,
            queued_data: queued_data.clone(),
            input: Mutex::default(),
            backlog_changed: Notify::new(),
            forget_estimate: AtomicBool::new(false),
            exited: Mutex::new(Some(exit_rx)),
        });
        (
            Transport {
                cmds,
                shared: shared.clone(),
                audio,
            },
            Events {
                rx: events,
                queued_data,
            },
            Ends {
                cmds: cmd_rx,
                audio: audio_rx,
                shared,
                exit: exit_tx,
            },
        )
    }

    /// Start a new peer connection and return the SDP offer for the browser.
    pub async fn offer(&self) -> Result<String, Error> {
        self.offer_reachable_at(Vec::new()).await
    }

    /// Like [`Transport::offer`], also advertising `public`: addresses this browser reached the
    /// host at.
    pub async fn offer_reachable_at(&self, public: Vec<IpAddr>) -> Result<String, Error> {
        let (tx, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Offer(public, tx))
            .await
            .map_err(|_| Error::Stopped)?;
        rx.await.map_err(|_| Error::Stopped)?
    }

    pub async fn accept_answer(&self, sdp: String) -> Result<(), Error> {
        let (tx, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Answer(sdp, tx))
            .await
            .map_err(|_| Error::Stopped)?;
        rx.await.map_err(|_| Error::Stopped)?
    }

    /// A trickled browser candidate.
    pub fn add_remote_candidate(&self, candidate: String) {
        if self.cmds.try_send(Cmd::Candidate(candidate)).is_err() {
            tracing::debug!("transport busy; dropping remote candidate");
        }
    }

    /// Whether the current peer connection is up (ICE and DTLS).
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    /// End the current peer connection.
    pub async fn shutdown(&self) {
        let _ = self.cmds.send(Cmd::Shutdown).await;
        let exited = self.shared.exited.lock().ignore_poison().take();
        if let Some(exited) = exited {
            let _ = exited.await;
        }
    }

    pub fn close(&self) {
        self.send_cmd(Cmd::Close);
    }

    /// Sends a command that must not be lost, without waiting.
    fn send_cmd(&self, cmd: Cmd) {
        if let Err(mpsc::error::TrySendError::Full(cmd)) = self.cmds.try_send(cmd) {
            let cmds = self.cmds.clone();
            tokio::spawn(async move {
                let _ = cmds.send(cmd).await;
            });
        }
    }

    /// Hand over the next encoded frame.
    pub fn send_video(&self, frame: EncodedFrame) {
        let lane = usize::from(frame.lane);
        if lane >= LANES {
            return;
        }
        let keyframe = frame.keyframe;
        let dropped = {
            let mut frames = self.shared.lanes[lane].frames.lock().ignore_poison();
            if keyframe {
                frames.clear();
            }
            frames.push_back(frame);
            if frames.len() > VIDEO_QUEUE {
                frames.pop_front()
            } else {
                None
            }
        };
        if let Some(old) = dropped {
            diag!(
                "video_queue_drop",
                "idx={} keyframe={} repair={}",
                old.frame_index,
                old.keyframe,
                old.recovers_from.is_some()
            );
            tracing::debug!(index = old.frame_index, "video queue full; frame dropped");
            if self.shared.connected.load(Ordering::Relaxed) {
                bump(&self.shared.trouble.lost_frames);
                if old.keyframe {
                    self.shared.keyframe_lost(lane);
                } else if old.recovers_from.is_some() {
                    self.shared.repair_lost(lane);
                }
            }
        }
        self.shared.notify.notify_one();
    }

    /// Hand input channel messages to `sink` as they arrive, starting with any that came in before
    /// it was set.
    pub fn set_input_sink(&self, sink: InputSink, transitions: u64) -> bool {
        let mut route = self.shared.input_route();
        if route.transitions != transitions {
            return false;
        }
        if std::mem::take(&mut route.overflowed) {
            sink(&ws_proto::InputEvent::ReleaseAll.encode());
        }
        for data in std::mem::take(&mut route.pending) {
            sink(&data);
        }
        route.sink = Some(sink);
        true
    }

    /// Send keyframe requests and repairs straight to `sink` (the encoder) from the run loop,
    /// instead of as events.
    pub fn set_video_sink(&self, lane: u8, sink: VideoSink) {
        let Some(state) = self.shared.lanes.get(usize::from(lane)) else {
            return;
        };
        let mut video = state.video.lock().ignore_poison();
        state.frames.lock().ignore_poison().clear();
        state.recovering.lock().ignore_poison().take();
        *video = Some(sink);
        drop(video);
        self.send_cmd(Cmd::VideoSink(lane, true));
    }

    /// The next offer is for another device: its estimate starts from
    /// [`TransportConfig::initial_bitrate_bps`], not from the last connection's (see
    /// [`ESTIMATE_KEPT_FOR`]).
    pub fn forget_estimate(&self) {
        self.shared.forget_estimate.store(true, Ordering::Relaxed);
    }

    /// Keyframe requests and repairs go back to being events.
    pub fn clear_video_sink(&self, lane: u8) {
        let Some(state) = self.shared.lanes.get(usize::from(lane)) else {
            return;
        };
        state.video.lock().ignore_poison().take();
        self.send_cmd(Cmd::VideoSink(lane, false));
    }

    /// Stop handing input to the sink; it waits for the next one.
    pub fn clear_input_sink(&self) {
        self.shared.input_route().sink = None;
    }

    /// How far behind the video send queue is, updated as it sends.
    pub fn send_backlog(&self, lane: u8) -> SendBacklog {
        self.shared.lanes[usize::from(lane).min(LANES - 1)]
            .backlog
            .clone()
    }

    /// Resolve when the send backlog has changed since the last time this returned.
    pub async fn backlog_changed(&self) {
        self.shared.backlog_changed.notified().await;
    }

    /// Change the most the bandwidth estimate probes up to (see
    /// [`TransportConfig::max_bitrate_bps`]), for this and later sessions.
    pub fn set_max_bitrate(&self, bps: u64) {
        if self.cmds.try_send(Cmd::MaxBitrate(bps)).is_err() {
            tracing::debug!("transport busy; dropping bitrate ceiling change");
        }
    }

    /// Sends game audio twice (`Some(true)`) or once whatever the loss, instead of leaving it to
    /// the loss policy (a receiver without RED still gets it once); for tests and measurements. It
    /// does not cross to the far side of a split.
    pub fn force_audio_redundancy(&self, on: Option<bool>) {
        if self.cmds.try_send(Cmd::ForceRedundancy(on)).is_err() {
            tracing::warn!("transport busy; dropping the redundancy override");
        }
    }

    /// Queue one Opus packet of game audio.
    pub fn send_audio(&self, packet: AudioPacket) {
        if self.audio.try_send(packet).is_err() {
            let n = self.shared.audio_drops.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!(
                    dropped = n,
                    "audio packets dropped: transport loop is behind"
                );
            }
        }
    }

    /// Write to a data channel by label (see [`ws_proto::channels`]).
    pub async fn send_data(
        &self,
        channel: &str,
        binary: bool,
        data: Vec<u8>,
    ) -> Result<bool, Error> {
        let (reply, rx) = oneshot::channel();
        self.cmds
            .send(Cmd::Data {
                channel: channel.to_string(),
                binary,
                data,
                reply,
            })
            .await
            .map_err(|_| Error::Stopped)?;
        rx.await.map_err(|_| Error::Stopped)?
    }
}

struct Driver {
    config: TransportConfig,
    net: Net,
    filter: SharedFilter,
    /// UDP destinations already reported to `filter` as confirmed.
    confirmed: HashSet<SocketAddr>,
    session: Option<Session>,
    shared: Arc<Shared>,
    /// The last bandwidth estimate, and when.
    last_estimate: Option<(u64, Instant)>,
    /// The best estimate of the connection before, and when, if its last one was a collapse the link
    /// did not confirm (see [`recover`]).
    unconfirmed_best: Option<(u64, Instant)>,
    first_send: FirstSend,
    /// [`Transport::force_audio_redundancy`], for this and later sessions.
    force_redundancy: Option<bool>,
    /// Opus packets and payload bytes written since the last stats, for the diag log (GOAL-50
    /// E9: packets per second in silence).
    audio_sent: (u64, u64),
}

/// When the current connection came up and which lanes have sent a frame on it since, for the
/// `first_send` diagnostic line: the end of the host's time to first frame (GOAL-50 A8). The first
/// `send` line can't mark it, because a pipeline opened before the connection came up writes
/// frames that are skipped until it does.
#[derive(Debug, Default)]
struct FirstSend {
    connected: Option<Instant>,
    sent: [bool; LANES],
}

impl FirstSend {
    fn connected(&mut self, now: Instant) {
        *self = Self {
            connected: Some(now),
            sent: [false; LANES],
        };
    }

    /// The time since the connection came up, if this is `lane`'s first frame sent on it.
    fn sent(&mut self, lane: usize, now: Instant) -> Option<Duration> {
        let since = now.saturating_duration_since(self.connected?);
        (!std::mem::replace(&mut self.sent[lane], true)).then_some(since)
    }
}

impl Driver {
    async fn run(
        mut self,
        mut cmds: mpsc::Receiver<Cmd>,
        mut packets: mpsc::Receiver<Packet>,
        mut audio: mpsc::Receiver<AudioPacket>,
    ) {
        let shared = self.shared.clone();
        let mut timer = timer::SessionTimer::new();
        loop {
            let deadline = self.drain();
            // After the drain, which may have ended the session, and before the sleep that needs
            // the resolution.
            timer.sync(self.session.is_some());
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(Cmd::Shutdown) => {
                        self.end_session();
                        return;
                    }
                    Some(cmd) => self.command(cmd),
                    None => return,
                },
                pkt = packets.recv() => {
                    let Some(pkt) = pkt else { return };
                    if let Some(s) = &mut self.session {
                        if s.accepts(pkt.proto, pkt.source, pkt.destination, &pkt.data) {
                            s.receive(Instant::now(), pkt.proto, pkt.source, pkt.destination, &pkt.data);
                        }
                    }
                }
                _ = shared.notify.notified() => {
                    for lane in 0..LANES {
                    let frames = std::mem::take(&mut *shared.lanes[lane].frames.lock().ignore_poison());
                    let batch = frames.len();
                    for frame in frames {
                        let Some(s) = &mut self.session else { break };
                        let next = s.next_index(lane);
                        let now = Instant::now();
                        let queue = ws_diag::enabled().then(|| s.queue_diag(lane, now));
                        let result = s.write_video(&frame, now);
                        if let Some((age, bytes, packets)) = queue {
                            diag!(
                                "send",
                                "lane={lane} idx={} key={} repair={} bytes={} result={result:?} since_enc_ms={:.2} batch={batch} pacer_age_ms={:.2} pacer_bytes={bytes} pacer_pkts={packets}",
                                frame.frame_index,
                                frame.keyframe,
                                frame.recovers_from.is_some(),
                                frame.data.len(),
                                mono_now().saturating_sub(frame.encode_done_time) as f64 / 1000.0,
                                age.as_secs_f64() * 1000.0,
                            );
                        }
                        if matches!(result, VideoWrite::Sent) {
                            if let Some(since) = self.first_send.sent(lane, now) {
                                diag!(
                                    "first_send",
                                    "lane={lane} idx={} key={} bytes={} since_connected_ms={:.2}",
                                    frame.frame_index,
                                    frame.keyframe,
                                    frame.data.len(),
                                    since.as_secs_f64() * 1000.0
                                );
                            }
                        }
                        match result {
                            VideoWrite::Sent if frame.keyframe => shared.keyframe_sent(lane),
                            VideoWrite::Sent => {
                                if next != Some(frame.frame_index) {
                                    bump(&shared.trouble.recovered);
                                    shared.recovered(lane);
                                }
                            }
                            VideoWrite::Skipped if frame.keyframe && s.is_connected() => {
                                bump(&shared.trouble.lost_frames);
                                shared.keyframe_lost(lane)
                            }
                            VideoWrite::Late => {
                                bump(&shared.trouble.late_frames);
                                shared.frame_dropped(lane, next, &frame)
                            }
                            VideoWrite::Broken => {
                                bump(&shared.trouble.lost_frames);
                                shared.frame_dropped(lane, next, &frame)
                            }
                            VideoWrite::Skipped => {}
                        }
                    }
                    }
                }
                Some(pkt) = audio.recv() => {
                    if let Some(s) = &mut self.session {
                        if s.write_audio(&pkt, Instant::now()) {
                            self.audio_sent.0 += 1;
                            self.audio_sent.1 += pkt.data.len() as u64;
                            ws_diag::audio_latency::handed(pkt.capture_time, "rtp");
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline.into()) => {
                    let now = Instant::now();
                    let late = now.saturating_duration_since(deadline);
                    if late > Duration::from_millis(4) {
                        diag!("loop_timer_late", "ms={:.2}", late.as_secs_f64() * 1000.0);
                    }
                    if let Some(s) = &mut self.session {
                        s.timeout(now);
                    }
                }
            }
        }
    }

    /// Flush the session's output; returns when it next needs a timeout.
    fn drain(&mut self) -> Instant {
        let Some(s) = &mut self.session else {
            return Instant::now() + Duration::from_secs(3600);
        };
        let deadline = s.poll(|step| match step {
            Step::Transmit {
                proto,
                source,
                destination,
                data,
            } => {
                if proto == Protocol::Udp && self.confirmed.insert(destination) {
                    self.filter
                        .lock()
                        .ignore_poison()
                        .confirm(destination);
                }
                if !self.net.send(proto, source, destination, data) {
                    diag!(
                        "send_drop",
                        "proto={proto:?} dst={destination} bytes={}",
                        data.len()
                    );
                    bump(&self.shared.trouble.send_drops);
                }
            }
            Step::Event(ev) => match ev {
                TransportEvent::Connected => {
                    self.first_send.connected(Instant::now());
                    self.unconfirmed_best = None;
                    self.shared.connected.store(true, Ordering::Relaxed);
                    self.shared.emit(TransportEvent::Connected);
                    for lane in 0..LANES {
                        self.shared.keyframe_sent(lane);
                        if lane == 0 || self.shared.has_sink(lane) {
                            self.shared.keyframe_needed(lane, "connected");
                        }
                    }
                }
                TransportEvent::KeyframeNeeded(lane) => {
                    bump(&self.shared.trouble.browser_keyframe_requests);
                    self.shared
                        .keyframe_needed(usize::from(lane).min(LANES - 1), "browser")
                }
                TransportEvent::Stats(mut stats) => {
                    stats.trouble = self.shared.trouble.take();
                    let (audio_pkts, audio_bytes) = std::mem::take(&mut self.audio_sent);
                    diag!(
                        "transport_stats",
                        "rtt_ms={:?} loss={:?} bwe={:?} bytes_tx={} trouble={:?} audio_pkts={audio_pkts} audio_bytes={audio_bytes}",
                        stats.rtt.map(|r| r.as_millis()),
                        stats.egress_loss,
                        stats.bwe,
                        stats.bytes_tx,
                        stats.trouble
                    );
                    self.shared.emit(TransportEvent::Stats(stats))
                }
                TransportEvent::TargetBitrate(bps) => {
                    self.last_estimate = Some((bps, Instant::now()));
                    self.shared.emit(TransportEvent::TargetBitrate(bps))
                }
                TransportEvent::Data { channel, data, .. }
                    if channel == channels::INPUT || channel == channels::INPUT_MOTION =>
                {
                    self.shared.input_route().input(data)
                }
                ev => self.shared.emit(ev),
            },
        });
        let alive = s.is_alive();
        if !alive {
            self.end_session();
        } else if let Some(s) = &mut self.session {
            let connected = s.is_connected();
            self.shared.connected.store(connected, Ordering::Relaxed);
            for lane in 0..LANES {
                let age = if connected {
                    s.queue_diag(lane, Instant::now()).0
                } else {
                    Duration::ZERO
                };
                self.shared.set_backlog(lane, age);
            }
        }
        deadline
    }

    /// Host candidates for the bound sockets, plus server-reflexive ones for the configured public
    /// addresses and `extra`.
    fn candidates(&self, extra: &[IpAddr]) -> Vec<str0m::Candidate> {
        let mut public = self.config.public_ips.clone();
        for ip in extra {
            let local = self.net.udp_addrs.iter().any(|a| a.ip() == *ip);
            if ip.is_ipv4()
                && !ip.is_loopback()
                && !ip.is_unspecified()
                && !local
                && !public.contains(ip)
            {
                public.push(*ip);
            }
        }
        session::candidates(&self.net.udp_addrs, &self.net.tcp_addrs, &public)
    }

    /// Where a new peer connection's bandwidth estimate starts.
    fn start_estimate(&self, now: Instant) -> u64 {
        let fresh = start_bps(self.config.initial_bitrate_bps);
        let kept = |estimate: Option<(u64, Instant)>| {
            let (bps, at) = estimate?;
            (now.saturating_duration_since(at) < ESTIMATE_KEPT_FOR).then_some(bps)
        };
        match kept(self.last_estimate) {
            Some(bps) => {
                let bps = recover::start_estimate(bps, kept(self.unconfirmed_best), fresh);
                ((bps as f64 * KEPT_ESTIMATE_SHARE) as u64).min(self.config.max_bitrate_bps)
            }
            None => fresh,
        }
    }

    /// Drop the session, reporting Disconnected unless already reported.
    fn end_session(&mut self) {
        if let Some(mut s) = self.session.take() {
            // One that never came up says nothing about the last that did.
            self.unconfirmed_best = s.unconfirmed_best().or(self.unconfirmed_best);
            if s.mark_down() {
                self.shared.emit(TransportEvent::Disconnected);
            }
            s.log_end();
        }
        self.shared.connected.store(false, Ordering::Relaxed);
        for lane in 0..LANES {
            self.shared.set_backlog(lane, Duration::ZERO);
        }
        self.shared.input_route().reset();
        self.filter.lock().ignore_poison().reset(None);
        self.confirmed.clear();
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Offer(extra, reply) => {
                self.end_session();
                if self.shared.forget_estimate.swap(false, Ordering::Relaxed) {
                    self.last_estimate = None;
                    self.unconfirmed_best = None;
                }
                let candidates = self.candidates(&extra);
                let now = Instant::now();
                let config = TransportConfig {
                    initial_bitrate_bps: self.start_estimate(now),
                    ..self.config.clone()
                };
                let result = Session::offer(&config, &candidates, now).map(|(mut s, sdp)| {
                    s.force_redundancy = self.force_redundancy;
                    let ufrag = s.local_ufrag();
                    self.filter.lock().ignore_poison().reset(Some(&ufrag));
                    self.session = Some(s);
                    sdp
                });
                let _ = reply.send(result);
            }
            Cmd::Answer(sdp, reply) => {
                let result = match &mut self.session {
                    Some(s) => s.accept_answer(&sdp),
                    None => Err(Error::NoSession),
                };
                let _ = reply.send(result);
            }
            Cmd::Candidate(c) => {
                if let Some(s) = &mut self.session {
                    s.add_remote_candidate(&c);
                }
            }
            Cmd::Close => self.end_session(),
            Cmd::Shutdown => unreachable!("handled by the run loop"),
            Cmd::VideoSink(..) => {}
            Cmd::ForceRedundancy(on) => {
                self.force_redundancy = on;
                if let Some(s) = &mut self.session {
                    s.force_redundancy = on;
                }
            }
            Cmd::MaxBitrate(bps) => {
                self.config.max_bitrate_bps = bps;
                if let Some(s) = &mut self.session {
                    s.set_max_bitrate(bps);
                }
            }
            Cmd::Data {
                channel,
                binary,
                data,
                reply,
            } => {
                let result = match &mut self.session {
                    Some(s) => s.write_data(&channel, binary, &data),
                    None => Err(Error::NoSession),
                };
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_estimate_switch_takes_only_a_sensible_rate() {
        assert_eq!(start_kbps_from_switch(None), None);
        assert_eq!(start_kbps_from_switch(Some("4000")), Some(4_000));
        assert_eq!(start_kbps_from_switch(Some(" 2000 ")), Some(2_000));
        // The ends of the range are in.
        assert_eq!(start_kbps_from_switch(Some("100")), Some(100));
        assert_eq!(start_kbps_from_switch(Some("50000")), Some(50_000));
        for value in [
            "", "0", "99", "50001", "-1", "4000.5", "4M", "NaN", "old", "4000000",
        ] {
            assert_eq!(start_kbps_from_switch(Some(value)), None, "{value:?}");
        }
    }

    #[test]
    fn first_send_is_once_per_lane_per_connection() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut first = FirstSend::default();
        // Frames written before any connection don't count.
        assert_eq!(first.sent(0, t), None);
        first.connected(t);
        assert_eq!(first.sent(0, t + ms(40)), Some(ms(40)));
        assert_eq!(first.sent(0, t + ms(50)), None);
        assert_eq!(first.sent(1, t + ms(60)), Some(ms(60)));
        // A new connection starts over.
        first.connected(t + ms(100));
        assert_eq!(first.sent(0, t + ms(130)), Some(ms(30)));
    }

    #[tokio::test]
    async fn a_backlog_change_between_waits_is_not_lost() {
        let (transport, _events, _ends) = Transport::new();
        transport.shared.set_backlog(0, Duration::from_millis(5));
        tokio::time::timeout(Duration::from_secs(1), transport.backlog_changed())
            .await
            .expect("the change made before waiting wakes the wait");
        for ms in [6, 7, 8] {
            transport.shared.set_backlog(0, Duration::from_millis(ms));
        }
        tokio::time::timeout(Duration::from_secs(1), transport.backlog_changed())
            .await
            .expect("the changes wake one wait");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), transport.backlog_changed())
                .await
                .is_err()
        );
        transport.shared.set_backlog(0, Duration::from_millis(8));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), transport.backlog_changed())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn input_waits_for_the_current_connections_sink_in_order() {
        let (transport, mut events) = Transport::start(TransportConfig {
            ips: vec![[127, 0, 0, 1].into()],
            udp_port: 0,
            tcp_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let shared = &transport.shared;
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = || -> InputSink {
            let got = got.clone();
            Box::new(move |d: &[u8]| got.lock().unwrap().push(d[0]))
        };

        shared.emit(TransportEvent::Connected);
        shared.input_route().input(vec![1]);
        shared.input_route().input(vec![2]);
        assert!(!transport.set_input_sink(sink(), 0));
        assert!(transport.set_input_sink(sink(), 1));
        shared.input_route().input(vec![3]);
        assert_eq!(*got.lock().unwrap(), [1, 2, 3]);

        // Going down drops the sink; input waits for the next one.
        shared.emit(TransportEvent::Disconnected);
        shared.input_route().input(vec![4]);
        assert_eq!(*got.lock().unwrap(), [1, 2, 3]);
        shared.emit(TransportEvent::Connected);
        assert!(transport.set_input_sink(sink(), 3));
        // What waited from the last state was dropped with it.
        assert_eq!(*got.lock().unwrap(), [1, 2, 3]);
        assert!(matches!(
            events.recv().await,
            Some(TransportEvent::Connected)
        ));

        transport.clear_input_sink();
        for i in 0..INPUT_PENDING + 5 {
            shared.input_route().input(vec![(i % 256) as u8]);
        }
        assert_eq!(shared.input_route().pending.len(), INPUT_PENDING);
        got.lock().unwrap().clear();
        assert!(transport.set_input_sink(sink(), 3));
        let got = got.lock().unwrap();
        assert_eq!(got[0], ws_proto::InputEvent::ReleaseAll.encode()[0]);
        assert_eq!(got[1..3], [5, 6]);
        assert_eq!(got.len(), INPUT_PENDING + 1);
    }

    #[tokio::test]
    async fn data_events_are_bounded_but_connection_events_never_drop() {
        let (transport, mut events) = Transport::start(TransportConfig {
            ips: vec![[127, 0, 0, 1].into()],
            udp_port: 0,
            tcp_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let shared = &transport.shared;
        let data = || TransportEvent::Data {
            channel: channels::FILE,
            binary: true,
            data: vec![0],
        };
        for _ in 0..DATA_QUEUE + 10 {
            shared.emit(data());
        }
        let control = TransportEvent::Data {
            channel: channels::CONTROL,
            binary: false,
            data: b"{}".to_vec(),
        };
        shared.emit(control.clone());
        shared.emit(TransportEvent::Connected);
        let mut got = Vec::new();
        while let Ok(ev) = events.try_recv() {
            got.push(ev);
        }
        assert_eq!(got.len(), DATA_QUEUE + 2);
        assert_eq!(got[DATA_QUEUE], control);
        assert_eq!(got.last(), Some(&TransportEvent::Connected));
        shared.emit(data());
        assert_eq!(events.try_recv().ok(), Some(data()));
    }

    #[tokio::test]
    async fn shutdown_frees_the_port() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (transport, _events) = Transport::start(TransportConfig {
            ips: vec![[127, 0, 0, 1].into()],
            udp_port: port,
            tcp_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let other = transport.clone();
        transport.shutdown().await;
        std::net::UdpSocket::bind(("127.0.0.1", port)).unwrap();
        assert!(matches!(other.offer().await, Err(Error::Stopped)));
    }

    #[tokio::test]
    async fn video_signals_go_to_the_sink_while_one_is_set() {
        let (transport, mut events) = Transport::start(TransportConfig {
            ips: vec![[127, 0, 0, 1].into()],
            udp_port: 0,
            tcp_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink_got = got.clone();
        transport.set_video_sink(0, Box::new(move |s| sink_got.lock().unwrap().push(s)));
        transport.shared.keyframe_needed(0, "test");
        transport.shared.signal_video(0, VideoSignal::FramesLost(7));
        assert_eq!(
            *got.lock().unwrap(),
            [VideoSignal::Keyframe, VideoSignal::FramesLost(7)]
        );
        assert!(events.try_recv().is_err());

        transport.shared.signal_video(1, VideoSignal::FramesLost(3));
        assert_eq!(
            events.try_recv().ok(),
            Some(TransportEvent::FramesLost(1, 3))
        );
        assert_eq!(got.lock().unwrap().len(), 2);

        transport.clear_video_sink(0);
        transport.shared.signal_video(0, VideoSignal::FramesLost(9));
        assert_eq!(
            events.try_recv().ok(),
            Some(TransportEvent::FramesLost(0, 9))
        );
    }
}
