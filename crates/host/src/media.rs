//! Runs the media side of a connection: starts capture, game audio, the mic and input when the
//! transport connects, stops them when it disconnects, and answers the browser's `control`
//! messages.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::block_in_place;
use ws_audio::{LoopbackConfig, MicConfig, MicReceiver};
use ws_capture::VideoPipeline;
use ws_input::DisplayRect;
use ws_proto::{
    ClientAudio, ClientControl, ClientStats, DecoderSupport, DisplayId, DisplayInfo, EncodedFrame,
    HostControl, UpdateState, VideoCodec, VideoConfig, VideoStats, channels,
};
use ws_transport::{
    Events, Transport, TransportConfig, TransportEvent, TransportStats, VideoSignal,
};

use crate::bottleneck::{self, Bottleneck};
use crate::clipboard::Clipboard;
use crate::codec::{self, BrowserDecoders, CodecChoice};
use crate::cursor::{CursorSession, CursorTarget};
use crate::files::{FileCommand, FileMsg, FileSession};
use crate::input::InputThread;
use crate::options::MediaOptions;
use crate::platform;
use crate::scale::{self, AutoScale};
use crate::serve::Event;
use crate::update;
use crate::uploads::{self, UploadMsg, UploadSession};
use crate::wake::{self, Absent, Nudge, Report, Step, Wake};

/// Encoded frames waiting for the hop to the transport.
const FRAME_QUEUE: usize = 1;
/// About 320 ms of 10 ms packets: a queue shorter than a scheduling hiccup drops audio.
const AUDIO_QUEUE: usize = 32;
const CONTROL_QUEUE: usize = 64;
/// A pipeline that stopped by itself is restarted after this pause.
const VIDEO_RESTART_DELAY: Duration = Duration::from_secs(1);
/// Encode this far below the bandwidth estimate.
const BWE_HEADROOM: f64 = 0.75;
/// Increases smaller than this fraction are not passed to the encoder.
const BITRATE_STEP_UP: f64 = 0.1;
/// Decreases follow sooner.
const BITRATE_STEP_DOWN: f64 = 0.02;
const MIN_KBPS: u32 = 500;
/// Room above the video ceiling the bandwidth estimate may probe for, for game audio and data
/// channels.
const NON_VIDEO_BPS: u64 = 500_000;
/// Replies kept while the `control` channel is not open yet.
const UNSENT_MAX: usize = 16;
/// A `setVideoConfig` that needs a new pipeline waits until the last one is at least this old.
const MIN_RESTART_GAP: Duration = Duration::from_secs(1);
/// The browser asks for a keyframe every 2 s while its video is stalled: this many asks within this
/// window restart the video.
const STALL_ASKS: usize = 3;
const STALL_WINDOW: Duration = Duration::from_secs(10);
/// At most this many stall restarts per backoff window.
const STALL_RESTARTS: usize = 3;
const STALL_BACKOFF: Duration = Duration::from_secs(60);
/// Most that one figure about the browser's sound counts for in a report (an hour in ms): the
/// browser could send anything.
const AUDIO_FIGURE_MAX: u32 = 3_600_000;
/// Sound stretched or squeezed by no more than this in a report is the buffer at its normal work:
/// one step is about 9 ms, and a clean link has two in some seconds. Measured on one PC; still to be
/// checked on Wi-Fi.
const AUDIO_STRETCH_MS: u32 = 30;
/// Reports after redundant audio goes off that can still count its second copies as discarded: the
/// browser's figures lag.
const AUDIO_COPIES_LAG: u8 = 2;
/// At most one line about bad sound in this time: a bad link has some every second.
const AUDIO_LINE_GAP: Duration = Duration::from_secs(5);

/// Video codecs the browser's answer accepted; `None` until known.
pub type AcceptedCodecs = watch::Receiver<Option<Vec<VideoCodec>>>;

/// How many peer connections signaling has set up, and for which paired device.
pub type PeerCount = watch::Receiver<Peer>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    pub count: u64,
    /// The paired device the current one is for.
    pub device: String,
}

/// What signaling tells media about the current peer connection.
pub struct Signaled {
    pub codecs: AcceptedCodecs,
    pub peers: PeerCount,
}

/// A control message for the log.
fn describe_client(msg: &ClientControl) -> String {
    match msg {
        ClientControl::SetClipboard { text } => {
            format!("SetClipboard {{ text: <{} bytes> }}", text.len())
        }
        other => format!("{other:?}"),
    }
}

/// See [`describe_client`].
fn describe_host(msg: &HostControl) -> String {
    match msg {
        HostControl::Clipboard { text } => format!("Clipboard {{ text: <{} bytes> }}", text.len()),
        other => format!("{other:?}"),
    }
}

/// Opens the clipboard sync, unless it is off or this session can't.
fn open_clipboard(
    opts: &MediaOptions,
    control_tx: &mpsc::Sender<HostControl>,
) -> Option<Clipboard> {
    if !opts.clipboard {
        tracing::info!("clipboard sharing is off (--no-clipboard)");
        return None;
    }
    let tx = control_tx.clone();
    let opened = Clipboard::open(move |text| {
        let _ = tx.try_send(HostControl::Clipboard { text });
    });
    match opened {
        Ok(clipboard) => Some(clipboard),
        Err(e) => {
            tracing::warn!("clipboard sharing is unavailable in this session: {e}");
            None
        }
    }
}

pub async fn run(
    transport: Transport,
    mut events: Events,
    opts: MediaOptions,
    signaled: Signaled,
    mut file_commands: mpsc::Receiver<FileCommand>,
    host_events: mpsc::UnboundedSender<Event>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let (control_tx, mut control_rx) = mpsc::channel(CONTROL_QUEUE);
    let (stopped_tx, mut stopped_rx) = mpsc::channel(4);
    let (later_tx, mut later_rx) = mpsc::channel(8);
    let (cursor_target, _) = watch::channel(CursorTarget::default());
    let Signaled { codecs, mut peers } = signaled;
    let clipboard = open_clipboard(&opts, &control_tx);
    platform::watch_display_state();
    let mut media = Media {
        transport,
        config: opts.video.clone(),
        display: opts.display,
        second: None,
        mic_enabled: false,
        audio: (opts.audio_kbps, opts.audio_frame_ms),
        audio_redundant: Arc::default(),
        opts,
        control_tx,
        clipboard,
        control_open: false,
        unsent: Vec::new(),
        stopped_tx,
        later_tx,
        cursor_target,
        display_origin: (0, 0),
        session: 0,
        rebuild_pending: false,
        generation: 0,
        last_bwe: None,
        previous_bwe: None,
        last_restart: None,
        autoscale: AutoScale::default(),
        bottleneck: Bottleneck::default(),
        client_stats: None,
        codecs,
        refused_codecs: Vec::new(),
        decoders: None,
        live: None,
        waking: None,
        last_nudge: None,
        absent: Absent::default(),
        parked: None,
        transfers: None,
        peer: 0,
        transfer_device: String::new(),
        peers: peers.clone(),
        transitions: 0,
        sent: Arc::default(),
        keyframe_requests: Arc::default(),
        browser_asks: Vec::new(),
        stall_restarts: Vec::new(),
        changed_modes: ChangedModes::default(),
        mode_busy: false,
        last_mode_change: None,
        host_events,
    };
    media.set_ceiling();
    if let Some(path) = ws_diag::path() {
        tracing::info!("WS_DIAG on: diagnostic log at {}", path.display());
    }
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(ev) => {
                    media.sync_peer();
                    let down = matches!(ev, TransportEvent::Disconnected);
                    let what = event_name(&ev);
                    let started = std::time::Instant::now();
                    media.event(ev);
                    if started.elapsed() > Duration::from_millis(5) {
                        ws_diag::diag!("media_slow_event", "ms={:.2} event={what}", started.elapsed().as_secs_f64() * 1000.0);
                    }
                    if down {
                        media.restore_host_resolution();
                    }
                    while down && control_rx.try_recv().is_ok() {}
                }
                None => break,
            },
            Some(msg) = control_rx.recv() => media.send_control(msg).await,
            Some(generation) = stopped_rx.recv() => media.video_stopped(generation),
            Some(later) = later_rx.recv() => media.later(later),
            Some(cmd) = file_commands.recv() => media.file_command(cmd),
            Ok(()) = peers.changed() => media.sync_peer(),
            _ = &mut shutdown => break,
        }
    }
    media.stop();
    if let Some(parked) = media.parked.take() {
        drop_blocking(parked);
    }
    if media.mode_busy {
        let wait = tokio::time::timeout(MODE_CHANGE_WAIT, async {
            while let Some(later) = later_rx.recv().await {
                if let Later::ModeSet { id, result, .. } = later {
                    if result.is_ok_and(|c| c.changed) {
                        media.changed_modes.add(id);
                    }
                    break;
                }
            }
        });
        if wait.await.is_err() {
            tracing::warn!("a resolution change did not finish; it may not be put back");
        }
    }
}

/// How long stopping waits for a resolution change in progress.
const MODE_CHANGE_WAIT: Duration = Duration::from_secs(10);

/// Work finished off the event loop, or due later.
enum Later {
    /// A deferred pipeline rebuild may run, if `session` is still current.
    Rebuild { session: u64 },
    ModeSet {
        session: u64,
        id: DisplayId,
        result: ws_capture::Result<ws_capture::ModeChange>,
    },
    /// A second after a resolution change, when the desktop has settled.
    ModeSettled { session: u64 },
    /// The connection has been down for [`TRANSFER_GRACE`]: end `peer`'s file transfers if it
    /// hasn't come back.
    TransfersExpire { peer: u64 },
    /// The connection has been down for [`PARK_FOR`] since `session` ended.
    ParkExpire { session: u64 },
    /// Time to look again for the monitors [`Media::waking`] waits for.
    WakeTick { session: u64 },
}

/// How long capture and game audio keep running after a connection drops.
const PARK_FOR: Duration = Duration::from_secs(15);

/// See [`Media::parked`].
struct Parked {
    video: Video,
    /// The display it captures.
    display: DisplayId,
    /// The rate its encoder runs at.
    bitrate_kbps: u32,
    audio: Option<platform::Loopback>,
}

/// How long file transfers wait for a dropped connection to come back.
const TRANSFER_GRACE: Duration = Duration::from_secs(30);

/// File transfers both ways for one peer connection.
struct Transfers {
    files: FileSession,
    uploads: UploadSession,
}

/// Displays whose resolution this host changed.
#[derive(Default)]
struct ChangedModes(Vec<DisplayId>);

impl ChangedModes {
    fn add(&mut self, id: DisplayId) {
        if !self.0.contains(&id) {
            self.0.push(id);
        }
    }

    fn take(&mut self) -> Vec<DisplayId> {
        std::mem::take(&mut self.0)
    }
}

impl Drop for ChangedModes {
    fn drop(&mut self) {
        restore_modes(self.take());
    }
}

fn restore_modes(ids: Vec<DisplayId>) {
    for id in ids {
        if let Err(e) = platform::restore_display_mode(id) {
            tracing::warn!(display = id.0, "restore resolution: {e}");
        }
    }
}

struct Media {
    transport: Transport,
    opts: MediaOptions,
    /// What the browser chose; kept across reconnects.
    config: VideoConfig,
    display: Option<DisplayId>,
    /// The display on the second video track, as the browser chose it.
    second: Option<DisplayId>,
    mic_enabled: bool,
    /// Game audio bitrate (kb/s) and Opus frame length (ms).
    audio: (u32, u32),
    /// Set while the transport sends audio twice, so that every capture keeps frames small enough
    /// for two to fit a packet.
    audio_redundant: Arc<AtomicBool>,
    control_tx: mpsc::Sender<HostControl>,
    /// The shared clipboard; `None` when it is off (`--no-clipboard`) or this session cannot open
    /// the Windows clipboard.
    clipboard: Option<Clipboard>,
    /// Replies made before the `control` channel opened wait here.
    control_open: bool,
    unsent: Vec<HostControl>,
    stopped_tx: mpsc::Sender<u64>,
    /// Hands work done elsewhere (or due later) back to the loop.
    later_tx: mpsc::Sender<Later>,
    /// Steers the session's cursor sender (see `cursor.rs`).
    cursor_target: watch::Sender<CursorTarget>,
    /// Desktop position of the streamed display's top-left corner; pointer positions are sent
    /// relative to it.
    display_origin: (i32, i32),
    /// Bumped on every disconnect.
    session: u64,
    /// `config` changed while the last rebuild was too recent; rebuild on [`Later::Rebuild`].
    rebuild_pending: bool,
    /// Bumped for every pipeline started.
    generation: u64,
    /// Latest bandwidth estimate of this connection, in bits per second.
    last_bwe: Option<u64>,
    /// The last connection's final estimate and when it went down: a connection back soon after
    /// starts from it, as the transport does.
    previous_bwe: Option<(u64, Instant)>,
    last_restart: Option<Instant>,
    /// Encodes below the configured size while the bitrate is too low.
    autoscale: AutoScale,
    /// Shrinks the picture further when the host's encoder or the browser's decoder is what limits
    /// the stream.
    bottleneck: Bottleneck,
    /// The browser's latest report and when it came.
    client_stats: Option<(ClientStats, Instant)>,
    codecs: AcceptedCodecs,
    /// Codecs this PC's encoder failed to start while H.264 then worked: never tried again while
    /// the host runs.
    refused_codecs: Vec<VideoCodec>,
    /// What the browser of this device last said it decodes; `None` until it says.
    decoders: Option<BrowserDecoders>,
    live: Option<Live>,
    /// Set while the monitors are waking; video that isn't running yet starts when it ends.
    waking: Option<Wake>,
    /// Kept across connections: monitors woken for one may still be coming back for the next.
    last_nudge: Option<Nudge>,
    absent: Absent,
    /// Capture and game audio of the last connection, kept running for [`PARK_FOR`] after it
    /// dropped.
    parked: Option<Parked>,
    /// Frames handed to the transport since the last stats report.
    sent: Arc<Mutex<SentFrames>>,
    /// Keyframe requests passed to the encoder since the last stats report.
    keyframe_requests: Arc<AtomicU32>,
    /// When the browser last asked for a keyframe itself.
    browser_asks: Vec<Instant>,
    /// When video was last restarted for a stall, to back off.
    stall_restarts: Vec<Instant>,
    /// Displays whose resolution this session changed, to put back.
    changed_modes: ChangedModes,
    /// A resolution change or restore is running.
    mode_busy: bool,
    last_mode_change: Option<Instant>,
    /// What the host user sees.
    host_events: mpsc::UnboundedSender<Event>,
    /// From when the `control` channel opens until another device connects.
    transfers: Option<Transfers>,
    /// The current peer connection.
    peer: u64,
    /// The device `transfers` and `previous_bwe` belong to.
    transfer_device: String,
    peers: PeerCount,
    /// Connected and Disconnected events handled, for [`Transport::set_input_sink`].
    transitions: u64,
}

#[derive(Debug, Default)]
struct SentFrames {
    frames: u32,
    bytes: u64,
    /// Sum of capture-to-encoded times.
    encode_micros: u64,
    /// Sum of times from entering the encoder to encoded (no pacing hold).
    encoder_micros: u64,
}

impl SentFrames {
    fn add(&mut self, frame: &EncodedFrame) {
        self.frames += 1;
        self.bytes += frame.data.len() as u64;
        self.encode_micros += frame.encode_done_time.saturating_sub(frame.capture_time);
        self.encoder_micros += frame
            .encode_done_time
            .saturating_sub(frame.encode_start_time);
    }
}

/// Sums of the browser's [`ClientAudio`] reports; `None` for a counter it doesn't have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AudioSums {
    ms: u64,
    /// Of `ms`, how much `discarded` leaves out, for audio sent twice.
    redundant_ms: u64,
    events: Option<u64>,
    concealed_ms: Option<u64>,
    silent_ms: Option<u64>,
    discarded: Option<u64>,
    lost: Option<u64>,
    inserted_ms: Option<u64>,
    removed_ms: Option<u64>,
    buffer_min_ms: Option<u32>,
    buffer_max_ms: Option<u32>,
    /// Sum and count of the reported buffer times, for the average.
    buffer: (u64, u64),
}

impl AudioSums {
    fn add(&mut self, a: &ClientAudio, redundant: bool) {
        fn sum(total: &mut Option<u64>, v: Option<u32>) {
            if let Some(v) = v {
                *total = Some(total.unwrap_or(0).saturating_add(v.into()));
            }
        }
        let ms = u64::from(a.interval_ms.unwrap_or(0));
        self.ms = self.ms.saturating_add(ms);
        if redundant {
            self.redundant_ms = self.redundant_ms.saturating_add(ms);
        }
        sum(&mut self.events, a.events);
        sum(&mut self.concealed_ms, a.concealed_ms);
        sum(&mut self.silent_ms, a.silent_ms);
        sum(&mut self.discarded, a.discarded);
        sum(&mut self.lost, a.lost);
        sum(&mut self.inserted_ms, a.inserted_ms);
        sum(&mut self.removed_ms, a.removed_ms);
        if let Some(ms) = a.buffer_ms {
            self.buffer_min_ms = Some(self.buffer_min_ms.map_or(ms, |m| m.min(ms)));
            self.buffer_max_ms = Some(self.buffer_max_ms.map_or(ms, |m| m.max(ms)));
            self.buffer.0 = self.buffer.0.saturating_add(ms.into());
            self.buffer.1 = self.buffer.1.saturating_add(1);
        }
    }

    fn seconds(&self) -> u64 {
        self.ms.saturating_add(500) / 1000
    }

    fn redundant_seconds(&self) -> u64 {
        self.redundant_ms.saturating_add(500) / 1000
    }

    fn buffer_avg_ms(&self) -> Option<u64> {
        self.buffer.0.checked_div(self.buffer.1)
    }
}

/// What the browser says about the sound it played in one connection, for the log: a crackle on a
/// phone leaves no other trace here.
struct AudioHealth {
    started: Instant,
    total: AudioSums,
    /// Since the last line. While all is well, only the latest report: a lost packet can be counted
    /// one report before the gap it leaves.
    unlogged: AudioSums,
    /// `unlogged` has trouble in it.
    trouble: bool,
    last_line: Option<Instant>,
    /// Since `started`.
    first_trouble: Option<Duration>,
    last_trouble: Option<Duration>,
    /// The browser gave at least one counter.
    counted: bool,
    /// Coming reports whose `discarded` may still have second copies in it.
    copies_left: u8,
}

impl AudioHealth {
    fn new(started: Instant) -> Self {
        Self {
            started,
            total: AudioSums::default(),
            unlogged: AudioSums::default(),
            trouble: false,
            last_line: None,
            first_trouble: None,
            last_trouble: None,
            counted: false,
            copies_left: 0,
        }
    }

    /// Takes a report in; returns what to log now, if anything. `redundant`: the transport sends
    /// audio twice.
    fn report(&mut self, now: Instant, a: &ClientAudio, redundant: bool) -> Option<AudioSums> {
        // The browser discards the second copy of every packet it already has, which is no fault,
        // and its count doesn't tell those from the others.
        let copies = redundant || self.copies_left > 0;
        self.copies_left = if redundant {
            AUDIO_COPIES_LAG
        } else {
            self.copies_left.saturating_sub(1)
        };
        let max = |v: Option<u32>| v.map(|v| v.min(AUDIO_FIGURE_MAX));
        let a = ClientAudio {
            interval_ms: max(a.interval_ms),
            concealed_ms: max(a.concealed_ms),
            silent_ms: max(a.silent_ms),
            events: max(a.events),
            discarded: max(a.discarded).map(|n| if copies { 0 } else { n }),
            lost: max(a.lost),
            inserted_ms: max(a.inserted_ms),
            removed_ms: max(a.removed_ms),
            buffer_ms: max(a.buffer_ms),
        };
        let nothing = ClientAudio {
            interval_ms: a.interval_ms,
            ..Default::default()
        };
        if a == nothing {
            return None;
        }
        self.counted = true;
        self.total.add(&a, copies);

        let stretched = a.inserted_ms.unwrap_or(0) + a.removed_ms.unwrap_or(0);
        let bad = a.events.unwrap_or(0) > 0
            || a.discarded.unwrap_or(0) > 0
            || stretched > AUDIO_STRETCH_MS;
        if !bad && !self.trouble {
            self.unlogged = AudioSums::default();
        }
        self.unlogged.add(&a, copies);
        if bad {
            let at = now.saturating_duration_since(self.started);
            self.first_trouble.get_or_insert(at);
            self.last_trouble = Some(at);
            self.trouble = true;
        }
        let too_soon = self
            .last_line
            .is_some_and(|at| now.saturating_duration_since(at) < AUDIO_LINE_GAP);
        if !self.trouble || too_soon {
            return None;
        }
        self.last_line = Some(now);
        self.trouble = false;
        Some(std::mem::take(&mut self.unlogged))
    }

    /// One line at the end, also when all went well: otherwise that looks the same as no reports.
    fn log_summary(&self) {
        if !self.counted {
            tracing::info!("sound in the browser: it reported no audio counters");
            return;
        }
        let t = &self.total;
        tracing::info!(
            seconds = t.seconds(),
            events = t.events,
            concealed_ms = t.concealed_ms,
            silent_ms = t.silent_ms,
            discarded = t.discarded,
            redundant_s = t.redundant_seconds(),
            lost = t.lost,
            inserted_ms = t.inserted_ms,
            removed_ms = t.removed_ms,
            buffer_min_ms = t.buffer_min_ms,
            buffer_avg_ms = t.buffer_avg_ms(),
            buffer_max_ms = t.buffer_max_ms,
            first_trouble_s = self.first_trouble.map(|d| d.as_secs()),
            last_trouble_s = self.last_trouble.map(|d| d.as_secs()),
            "sound in the browser: whole session"
        );
    }
}

fn log_audio_trouble(s: &AudioSums) {
    tracing::info!(
        seconds = s.seconds(),
        events = s.events,
        concealed_ms = s.concealed_ms,
        silent_ms = s.silent_ms,
        discarded = s.discarded,
        redundant_s = s.redundant_seconds(),
        lost = s.lost,
        inserted_ms = s.inserted_ms,
        removed_ms = s.removed_ms,
        buffer_ms = s.buffer_avg_ms(),
        "sound in the browser: gaps or stretching"
    );
}

/// What runs while a browser is connected.
struct Live {
    input: Option<InputThread>,
    _cursor: CursorSession,
    video: Option<Video>,
    /// The second monitor's stream, while one is chosen and running.
    second: Option<Second>,
    /// Held only to keep game audio capture running.
    audio: Option<platform::Loopback>,
    audio_health: AudioHealth,
    mic: Option<(platform::Mic, MicReceiver)>,
    bitrate_kbps: u32,
}

/// The second video track's capture.
struct Second {
    video: Video,
    display: DisplayId,
    bitrate_kbps: u32,
}

struct Video {
    pipeline: VideoPipeline,
    generation: u64,
    /// What it was started with.
    config: VideoConfig,
}

impl Media {
    fn event(&mut self, ev: TransportEvent) {
        match ev {
            TransportEvent::Connected => {
                self.transitions += 1;
                self.start()
            }
            TransportEvent::Disconnected => {
                self.transitions += 1;
                self.stop()
            }
            TransportEvent::KeyframeNeeded(lane) => {
                ws_diag::diag!("media_event", "keyframe_needed lane={lane}");
                if let Some(v) = self.lane_video(lane) {
                    self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    v.pipeline.request_keyframe();
                }
            }
            TransportEvent::FramesLost(lane, from) => {
                ws_diag::diag!("media_event", "frames_lost lane={lane} from={from}");
                if let Some(v) = self.lane_video(lane) {
                    v.pipeline.recover_from(from);
                }
            }
            TransportEvent::TargetBitrate(bps) => {
                let video = self.live.as_ref().is_some_and(|l| l.video.is_some());
                self.to_files(FileMsg::Bitrate(video.then_some(bps)));
                self.target_bitrate(bps)
            }
            TransportEvent::Data {
                channel,
                binary,
                data,
            } => match channel {
                channels::CONTROL if !binary => self.control(&data),
                channels::FILE if binary => self.to_uploads(UploadMsg::Data(data)),
                other => tracing::debug!(channel = other, binary, "ignoring data channel message"),
            },
            TransportEvent::MicAudio(packet) => {
                if let Some((_, rx)) = self.live.as_ref().and_then(|l| l.mic.as_ref()) {
                    rx.push(packet.sequence as u16, &packet.data);
                }
            }
            TransportEvent::Stats(s) => {
                tracing::debug!(?s, "transport stats");
                let sent = std::mem::take(&mut *self.sent.lock().expect("sent stats lock"));
                self.check_scale(&s, &sent);
                self.check_bottleneck(&s, &sent);
                follow_redundancy(&self.audio_redundant, &s);
                self.report_stats(&s, sent);
            }
            TransportEvent::ChannelOpen(c) => {
                tracing::debug!(channel = c, "channel open");
                if c == channels::CONTROL {
                    self.control_open = true;
                    if self.transfers.is_some() {
                        self.to_files(FileMsg::Reoffer);
                    } else {
                        self.transfers = Some(Transfers {
                            files: FileSession::start(
                                self.transport.clone(),
                                self.control_tx.clone(),
                                self.host_events.clone(),
                            ),
                            uploads: self.new_uploads(),
                        });
                    }
                    self.reply(HostControl::Uploads {
                        enabled: self.opts.upload_dir.is_some(),
                        max_size: uploads::MAX_SIZE,
                    });
                    if let Some(clipboard) = &self.clipboard {
                        clipboard.set_active(true);
                    }
                    self.reply(HostControl::RemoteUpdate {
                        enabled: self.opts.update_log.is_some()
                            && update::available()
                            && update::can_update_from_source(),
                    });
                    self.reply(HostControl::Capabilities {
                        clipboard: self.clipboard.is_some(),
                        sas: crate::sas::available(),
                        host_name: computer_name(),
                        version: env!("CARGO_PKG_VERSION").into(),
                    });
                    for msg in std::mem::take(&mut self.unsent) {
                        self.reply(msg);
                    }
                    let origin = self.display_origin;
                    self.cursor_target.send_modify(|t| t.origin = Some(origin));
                }
            }
            TransportEvent::ChannelClosed(c) => {
                tracing::debug!(channel = c, "channel closed");
                if c == channels::CONTROL {
                    self.control_open = false;
                    if let Some(clipboard) = &self.clipboard {
                        clipboard.set_active(false);
                    }
                    self.transfers = None;
                    self.cursor_target.send_modify(|t| t.origin = None);
                }
            }
            TransportEvent::ChannelLow(channels::FILE) => self.to_files(FileMsg::ChannelLow),
            TransportEvent::ChannelLow(_) => {}
        }
    }

    fn start(&mut self) {
        // Before anything chooses a display.
        self.wake_monitors();
        if let Some(live) = &self.live {
            if let Some(v) = &live.video {
                v.pipeline.request_keyframe();
            }
            if let Some(input) = &live.input {
                self.route_input(input);
            }
            return;
        }
        tracing::info!("browser connected; starting media");
        let rumble = {
            let tx = self.control_tx.clone();
            move |msg| {
                let _ = tx.try_send(msg);
            }
        };
        let display_rect = self.chosen_display().map(|d| rect(&d));
        let no_display = display_rect.is_none();
        let input = InputThread::start(display_rect, self.opts.gamepad, rumble)
            .inspect_err(|e| tracing::error!("input thread: {e}"))
            .ok();
        if let Some(input) = &input {
            self.route_input(input);
        }

        let parked = self.parked.take();
        let (parked_video, parked_audio) = match parked {
            Some(p) => {
                let display = self.chosen_display().map(|d| d.id);
                // Capture that ran while the monitors slept may have moved to another one.
                let video = if self.waking.is_none() && display == Some(p.display) {
                    Some((p.video, p.bitrate_kbps))
                } else {
                    drop_blocking(p.video);
                    None
                };
                (video, p.audio)
            }
            None => (None, None),
        };
        let audio = if let Some(capture) = parked_audio {
            platform::set_audio(&capture, self.audio.0 * 1000, self.audio.1);
            Some(capture)
        } else if self.opts.game_audio {
            let (tx, rx) = mpsc::channel(AUDIO_QUEUE);
            let config = LoopbackConfig {
                device: self.opts.audio_device.clone(),
                bitrate: self.audio.0 * 1000,
                frame_ms: self.audio.1,
                redundant: self.audio_redundant.clone(),
            };
            match block_in_place(|| platform::start_loopback(config, tx)) {
                Ok(capture) => {
                    tokio::spawn(forward_audio(rx, self.transport.clone()));
                    Some(capture)
                }
                Err(e) => {
                    tracing::warn!("game audio off: {e}");
                    None
                }
            }
        } else {
            None
        };

        let cursor = CursorSession::start(self.transport.clone(), self.cursor_target.subscribe());
        if self.transfers.is_some() {
            self.control_open = true;
        }
        self.live = Some(Live {
            input,
            _cursor: cursor,
            video: None,
            second: None,
            audio,
            audio_health: AudioHealth::new(Instant::now()),
            mic: None,
            bitrate_kbps: self.start_kbps(),
        });
        if self.mic_enabled {
            self.start_mic();
        }
        if let Some((video, bitrate_kbps)) = parked_video {
            tracing::info!("picking up the running capture");
            self.attach_video(0, &video.pipeline);
            video.pipeline.request_keyframe();
            let live = self.live.as_mut().expect("just set");
            live.bitrate_kbps = bitrate_kbps;
            live.video = Some(video);
            self.apply_bitrate(true);
            if self.video_outdated() {
                self.request_rebuild();
            }
            self.sync_second();
            return;
        }
        if no_display && self.waking.is_none() {
            self.wait_for_displays(Wake::new(Instant::now()));
        }
        if self.waking.is_none() {
            self.first_video();
        }
    }

    /// Starts the video of a new connection.
    fn first_video(&mut self) {
        if let Err(e) = self.start_video() {
            tracing::error!("video: {e}");
            self.error(format!("video is not available: {e}"));
        }
    }

    /// Nudges monitors that aren't on, or takes up the wait for ones an earlier connection woke.
    fn wake_monitors(&mut self) {
        let state = platform::display_state();
        if wake::should_nudge(state) {
            block_in_place(platform::wake_displays);
            let now = Instant::now();
            self.last_nudge = Some(Nudge::new(now, state));
            if self.waking.is_none() {
                self.wait_for_displays(Wake::new(now));
            }
            if let Some(waking) = &mut self.waking {
                waking.nudged(now, state);
            }
        } else if let (None, Some(nudge)) = (&self.waking, self.last_nudge) {
            let displays = block_in_place(ws_capture::list_displays).unwrap_or_default();
            let wanted = self.absent.wanted(&displays, self.display, self.second);
            if let Some(wake) = nudge.resume(Instant::now(), &displays, &wanted) {
                self.wait_for_displays(wake);
            }
        }
    }

    /// Waits for the monitors off the event loop.
    fn wait_for_displays(&mut self, wake: Wake) {
        self.waking = Some(wake);
        self.schedule_wake_tick();
    }

    fn schedule_wake_tick(&self) {
        let (tx, session) = (self.later_tx.clone(), self.session);
        tokio::spawn(async move {
            tokio::time::sleep(wake::TICK).await;
            let _ = tx.send(Later::WakeTick { session }).await;
        });
    }

    fn wake_tick(&mut self) {
        let Some(mut waking) = self.waking.take() else {
            return;
        };
        let displays = block_in_place(ws_capture::list_displays).unwrap_or_default();
        let wanted = self.absent.wanted(&displays, self.display, self.second);
        let state = platform::display_state();
        match waking.step(Instant::now(), state, &displays, &wanted) {
            Step::Wait { nudge } => {
                if nudge {
                    block_in_place(platform::wake_displays);
                    self.last_nudge = Some(Nudge::new(Instant::now(), state));
                }
                self.waking = Some(waking);
                self.schedule_wake_tick();
            }
            Step::Done(report) => {
                self.absent.wait_ended(&displays, self.second);
                match report {
                    Some(Report::Woke(after)) => tracing::info!(
                        ms = after.as_millis() as u64,
                        "the monitors were asleep; woke them"
                    ),
                    Some(Report::DidNotWake(after)) => tracing::warn!(
                        ms = after.as_millis() as u64,
                        "the monitors did not all come on"
                    ),
                    None => {}
                }
                if self.live.as_ref().is_some_and(|l| l.video.is_none()) {
                    self.first_video();
                    // The list the browser has may be from before they woke.
                    self.send_displays();
                    self.display_changed();
                }
            }
        }
    }

    /// Whether the running pipeline differs from what the current config asks for.
    fn lane_video(&self, lane: u8) -> Option<&Video> {
        let live = self.live.as_ref()?;
        match lane {
            0 => live.video.as_ref(),
            1 => live.second.as_ref().map(|s| &s.video),
            _ => None,
        }
    }

    fn video_outdated(&self) -> bool {
        let Some(video) = self.live.as_ref().and_then(|l| l.video.as_ref()) else {
            return false;
        };
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        let wanted = VideoConfig {
            codec: self.streaming_codec().unwrap_or(self.config.codec),
            width,
            height,
            bitrate_kbps: video.config.bitrate_kbps,
            ..self.config.clone()
        };
        wanted != video.config
    }

    /// Keyframe requests and repairs go from the transport's run loop straight to `pipeline`'s
    /// capture thread, never waiting behind this loop.
    fn attach_video(&self, lane: u8, pipeline: &VideoPipeline) {
        let control = pipeline.control();
        let requests = self.keyframe_requests.clone();
        self.transport.set_video_sink(
            lane,
            Box::new(move |signal| match signal {
                VideoSignal::Keyframe => {
                    requests.fetch_add(1, Ordering::Relaxed);
                    control.request_keyframe();
                }
                VideoSignal::FramesLost(from) => control.recover_from(from),
            }),
        );
    }

    fn stop(&mut self) {
        self.control_open = false;
        self.unsent.clear();
        if let Some(bps) = self.last_bwe.take() {
            self.previous_bwe = Some((bps, Instant::now()));
        }
        self.rebuild_pending = false;
        self.waking = None;
        self.autoscale.reset();
        self.bottleneck.reset();
        self.client_stats = None;
        self.session += 1;
        self.keyframe_requests.store(0, Ordering::Relaxed);
        self.transport.clear_video_sink(0);
        self.transport.clear_video_sink(1);
        self.cursor_target.send_replace(CursorTarget::default());
        self.mic_enabled = false;
        self.audio = (self.opts.audio_kbps, self.opts.audio_frame_ms);
        self.audio_redundant.store(false, Ordering::Relaxed);
        *self.sent.lock().expect("sent stats lock") = SentFrames::default();
        self.transport.clear_input_sink();
        if let Some(old) = self.parked.take() {
            drop_blocking(old);
        }
        if let Some(mut live) = self.live.take() {
            live.audio_health.log_summary();
            match (live.video.take(), self.display) {
                (Some(video), Some(display)) => {
                    self.parked = Some(Parked {
                        video,
                        display,
                        bitrate_kbps: live.bitrate_kbps,
                        audio: live.audio.take(),
                    });
                    let (tx, session) = (self.later_tx.clone(), self.session);
                    tokio::spawn(async move {
                        tokio::time::sleep(PARK_FOR).await;
                        let _ = tx.send(Later::ParkExpire { session }).await;
                    });
                }
                (video, _) => drop_blocking(video),
            }
            drop_blocking(live);
            tracing::info!("browser disconnected; media stopped");
        }
        if self.transfers.is_some() {
            let (tx, peer) = (self.later_tx.clone(), self.peer);
            tokio::spawn(async move {
                tokio::time::sleep(TRANSFER_GRACE).await;
                let _ = tx.send(Later::TransfersExpire { peer }).await;
            });
        }
    }

    /// When signaling has set up a new peer connection: for another device, the file transfers end;
    /// for the same one, transfers in progress end but the offers stay, and are made again once its
    /// `control` channel opens.
    fn sync_peer(&mut self) {
        let Peer { count, device } = self.peers.borrow().clone();
        if count == self.peer {
            return;
        }
        self.peer = count;
        if device != self.transfer_device {
            self.transfer_device = device;
            self.transfers = None;
            // Another device does not start from this one's bandwidth or decoders.
            self.previous_bwe = None;
            self.decoders = None;
        } else if self.transfers.is_some() {
            self.to_files(FileMsg::Reconnected);
            let uploads = self.new_uploads();
            if let Some(t) = &mut self.transfers {
                t.uploads = uploads;
            }
        }
    }

    fn new_uploads(&self) -> UploadSession {
        UploadSession::start(
            self.opts.upload_dir.clone(),
            self.control_tx.clone(),
            self.host_events.clone(),
        )
    }

    /// Input goes from the transport straight to `input`, unless this loop is behind on connection
    /// changes.
    fn route_input(&self, input: &InputThread) {
        if !self
            .transport
            .set_input_sink(Box::new(input.sink()), self.transitions)
        {
            tracing::debug!("input thread is for an earlier connection; not routing input to it");
        }
    }

    fn start_mic(&mut self) {
        let Some(device) = self.opts.mic_device.clone() else {
            return;
        };
        let Some(live) = &mut self.live else { return };
        if live.mic.is_some() {
            return;
        }
        let config = MicConfig {
            device,
            ..Default::default()
        };
        match block_in_place(|| platform::start_mic(config)) {
            Ok(mic) => live.mic = Some(mic),
            Err(e) => {
                tracing::warn!("browser mic off: {e}");
                self.mic_enabled = false;
                self.reply(HostControl::MicUnavailable {
                    message: format!("the mic can't play on the host: {e}"),
                });
            }
        }
    }

    /// The display to stream: the client's or configured choice if it still exists, else the
    /// primary.
    fn chosen_display(&self) -> Option<DisplayInfo> {
        let displays = ws_capture::list_displays().ok()?;
        pick_display(&displays, self.display).cloned()
    }

    /// (Re)starts capture with the current config.
    fn start_video(&mut self) -> anyhow::Result<()> {
        let Some(live) = &mut self.live else {
            return Ok(());
        };
        if let Some(video) = live.video.take() {
            self.transport.clear_video_sink(0);
            drop_blocking(video);
        }
        self.stop_second();
        let displays = ws_capture::list_displays()?;
        self.absent.seen(&displays);
        let info = pick_display(&displays, self.display)
            .ok_or_else(|| anyhow::anyhow!("no display to capture"))?
            .clone();
        let choice = self.codec_choice().ok_or_else(|| {
            anyhow::anyhow!("the browser accepted none of the video codecs the host encodes")
        })?;
        let codec = choice.codec;
        if !choice.auto
            && codec != self.config.codec
            && !self.refused_codecs.contains(&self.config.codec)
        {
            let msg = format!(
                "the browser can't decode {:?}; streaming {codec:?} instead",
                self.config.codec
            );
            tracing::warn!("{msg}");
            self.error(msg);
        }
        let start_kbps = self.start_kbps();
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        let mut config = VideoConfig {
            codec,
            bitrate_kbps: start_kbps,
            width,
            height,
            ..self.config.clone()
        };
        let (tx, rx) = mpsc::channel(FRAME_QUEUE);
        let backlog = self.transport.send_backlog(0);
        let max = (self.config.width, self.config.height);
        let pipeline = match block_in_place(|| {
            VideoPipeline::start(info.id, config.clone(), max, tx.clone(), backlog.clone())
        }) {
            Ok(p) => p,
            Err(e) => {
                let refused = config.codec;
                let Some(fallback) = self.fallback_codec(choice, refused) else {
                    return Err(e.into());
                };
                let msg = format!("this PC can't encode {refused:?} ({e}); streaming {fallback:?}");
                config.codec = fallback;
                let pipeline = block_in_place(|| {
                    VideoPipeline::start(info.id, config.clone(), max, tx, backlog)
                })
                .map_err(|_| e)?;
                tracing::warn!("{msg}");
                self.error(msg);
                self.refused_codecs.push(refused);
                pipeline
            }
        };
        if self.live.is_none() {
            return Ok(());
        }
        self.attach_video(0, &pipeline);
        let Some(live) = &mut self.live else {
            return Ok(());
        };
        self.generation += 1;
        tokio::spawn(forward_video(
            rx,
            self.transport.clone(),
            Some(self.sent.clone()),
            self.stopped_tx.clone(),
            self.generation,
            0,
        ));
        live.video = Some(Video {
            pipeline,
            generation: self.generation,
            config: config.clone(),
        });
        live.bitrate_kbps = start_kbps;
        self.last_restart = Some(Instant::now());
        if let Some(input) = &live.input {
            input.set_display(0, rect(&info));
        }
        self.display = Some(info.id);
        self.set_display_origin(&info);
        tracing::info!(display = info.id.0, ?config, "streaming");
        ws_diag::diag!("streaming", "display={} config={config:?}", info.id.0);
        self.sync_second();
        Ok(())
    }

    fn video_stopped(&mut self, generation: u64) {
        let second_current = self
            .live
            .as_ref()
            .and_then(|l| l.second.as_ref())
            .is_some_and(|s| s.video.generation == generation);
        if second_current {
            tracing::warn!("second capture pipeline stopped; restarting it");
            self.stop_second();
            self.sync_second();
            return;
        }
        let current = self
            .live
            .as_ref()
            .and_then(|l| l.video.as_ref())
            .is_some_and(|v| v.generation == generation);
        if !current {
            return;
        }
        tracing::warn!("capture pipeline stopped; restarting it");
        if let Err(e) = self.start_video() {
            tracing::error!("video: {e}");
            self.error(format!("video stopped: {e}"));
        }
    }

    /// Where the encoder starts: under the current estimate, never above the configured rate.
    fn start_kbps(&self) -> u32 {
        self.split_kbps()[0]
    }

    /// The current bandwidth estimate, or what a new connection starts from.
    fn estimate_bps(&self) -> u64 {
        self.last_bwe.unwrap_or_else(|| match self.previous_bwe {
            Some((bps, at)) if at.elapsed() < ws_transport::ESTIMATE_KEPT_FOR => {
                (bps as f64 * ws_transport::KEPT_ESTIMATE_SHARE) as u64
            }
            _ => TransportConfig::default().initial_bitrate_bps,
        })
    }

    /// The encoder target of each stream.
    fn split_kbps(&self) -> [u32; 2] {
        let bwe = self.estimate_bps();
        let cap = self.config.bitrate_kbps;
        let live = self.live.as_ref();
        let pixels = |v: &Video| f64::from(v.config.width) * f64::from(v.config.height);
        let (Some(main), Some(second)) = (
            live.and_then(|l| l.video.as_ref()),
            live.and_then(|l| l.second.as_ref()),
        ) else {
            return [target_kbps(bwe, cap), 0];
        };
        let (p0, p1) = (pixels(main).max(1.0), pixels(&second.video).max(1.0));
        let share = p0 / (p0 + p1);
        let cap1 = (f64::from(cap) * (p1 / p0).powf(0.9)) as u32;
        [
            target_kbps((bwe as f64 * share) as u64, cap),
            target_kbps((bwe as f64 * (1.0 - share)) as u64, cap1),
        ]
    }

    /// Lets the bandwidth estimate probe up to the browser's bitrate setting, and no further.
    fn set_ceiling(&self) {
        let streams = if self.second.is_some() { 2.0 } else { 1.0 };
        let video = (f64::from(self.config.bitrate_kbps) * streams * 1000.0 / BWE_HEADROOM) as u64;
        self.transport.set_max_bitrate(video + NON_VIDEO_BPS);
    }

    /// The scale step to encode at: the larger of the bitrate's and the bottleneck's, held to the
    /// browser's floor.
    fn scale_step(&self) -> usize {
        let c = &self.config;
        scale::clamp_step(
            self.autoscale.step().max(self.bottleneck.step()),
            c.width,
            c.height,
            c.min_scale_percent,
        )
    }

    /// Judges which end limits the stream (see [`crate::bottleneck`]) and shrinks the picture if
    /// the host's encoder or the browser's decoder does.
    fn check_bottleneck(&mut self, s: &TransportStats, sent: &SentFrames) {
        let Some(live) = &self.live else { return };
        if live.video.is_none() {
            return;
        }
        let c = &self.config;
        let host = bottleneck::HostSample {
            fps_target: c.fps,
            fps: sent.frames as f32,
            encode_ms: if sent.frames == 0 {
                0.0
            } else {
                sent.encoder_micros as f32 / sent.frames as f32 / 1000.0
            },
            dropped: s.trouble.late_frames + s.trouble.lost_frames + s.trouble.send_drops,
            loss: s.egress_loss,
        };
        let client = self
            .client_stats
            .as_ref()
            .filter(|(_, at)| at.elapsed() < bottleneck::CLIENT_STATS_TTL)
            .map(|(c, _)| c.clone());
        let out = self.bottleneck.update(
            Instant::now(),
            host,
            client.as_ref(),
            c.width,
            c.height,
            c.min_scale_percent,
            self.autoscale.step(),
        );
        if let Some(report) = out.report {
            ws_diag::diag!(
                "bottleneck",
                "limiter={:?} scale={} step={} detail={}",
                report.limiter,
                report.scale_percent,
                self.bottleneck.step(),
                report.detail
            );
            if self.control_open {
                self.reply(HostControl::Bottleneck(report));
            }
        }
        if let Some(step) = out.step {
            tracing::info!(step, "bottleneck: encoding at a new size");
            self.request_rebuild();
        }
    }

    /// Tells the browser how the host side of the stream is doing.
    fn report_stats(&mut self, s: &TransportStats, sent: SentFrames) {
        let Some(live) = &self.live else { return };
        if live.video.is_none() || !self.control_open {
            return;
        }
        let keyframe_requests = self.keyframe_requests.swap(0, Ordering::Relaxed);
        self.reply(HostControl::VideoStats(VideoStats {
            encoder_kbps: live.bitrate_kbps,
            max_kbps: self.config.bitrate_kbps,
            bwe_kbps: s.bwe.map(|b| (b / 1000) as u32),
            fps: sent.frames as f32,
            sent_kbps: (sent.bytes * 8 / 1000) as u32,
            encode_ms: if sent.frames == 0 {
                0.0
            } else {
                sent.encode_micros as f32 / sent.frames as f32 / 1000.0
            },
            keyframe_requests,
            loss: s.egress_loss,
            browser_keyframe_requests: s.trouble.browser_keyframe_requests,
            late_frames: s.trouble.late_frames,
            lost_frames: s.trouble.lost_frames,
            send_drops: s.trouble.send_drops,
            recovered_frames: s.trouble.recovered,
        }));
    }

    fn target_bitrate(&mut self, bps: u64) {
        self.last_bwe = Some(bps);
        self.apply_bitrate(false);
    }

    /// Restarts the pipeline at another size when the bitrate has been too low (or plenty) for the
    /// current one for a while.
    fn check_scale(&mut self, s: &TransportStats, sent: &SentFrames) {
        if !self.live.as_ref().is_some_and(|l| l.video.is_some()) {
            return;
        }
        let load = scale::Load {
            kbps: self.start_kbps(),
            sent_kbps: (sent.bytes * 8 / 1000) as u32,
            dropped: s.trouble.late_frames + s.trouble.lost_frames + s.trouble.send_drops > 0,
        };
        let c = &self.config;
        let step = self.autoscale.update(
            Instant::now(),
            load,
            c.width,
            c.height,
            c.fps,
            c.min_scale_percent,
        );
        ws_diag::diag!(
            "autoscale_tick",
            "step={} kbps={} sent_kbps={} dropped={}",
            self.autoscale.step(),
            load.kbps,
            load.sent_kbps,
            load.dropped
        );
        let Some(step) = step else { return };
        let (width, height) = scale::size(c.width, c.height, step);
        tracing::info!(
            kbps = load.kbps,
            sent_kbps = load.sent_kbps,
            width,
            height,
            "bitrate changed; encoding at a new size"
        );
        ws_diag::diag!(
            "autoscale",
            "step={step} size={width}x{height} kbps={} sent_kbps={}",
            load.kbps,
            load.sent_kbps
        );
        self.request_rebuild();
    }

    /// Moves the encoder to the target for the latest estimate, unless the change is too small to
    /// matter.
    fn apply_bitrate(&mut self, force: bool) {
        let [kbps, kbps2] = self.split_kbps();
        let Some(live) = &mut self.live else { return };
        if let Some(second) = &mut live.second {
            if force || worth_changing(second.bitrate_kbps, kbps2) {
                second.video.pipeline.set_bitrate(kbps2);
                second.bitrate_kbps = kbps2;
            }
        }
        let Some(video) = &live.video else { return };
        if force || worth_changing(live.bitrate_kbps, kbps) {
            ws_diag::diag!(
                "encoder_bitrate",
                "kbps={kbps} from={} bwe={:?}",
                live.bitrate_kbps,
                self.last_bwe
            );
            tracing::debug!(kbps, "encoder bitrate");
            video.pipeline.set_bitrate(kbps);
            live.bitrate_kbps = kbps;
        }
    }

    fn control(&mut self, data: &[u8]) {
        let msg: ClientControl = match serde_json::from_slice(data) {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!("bad control message: {e}");
                return;
            }
        };
        tracing::debug!("control {}", describe_client(&msg));
        match msg {
            ClientControl::ListDisplays => {
                self.send_displays();
                self.display_changed();
            }
            ClientControl::SetHostResolution { width, height } => {
                self.set_host_resolution(width, height)
            }
            ClientControl::RestoreHostResolution => self.restore_host_resolution(),
            ClientControl::Decoders { decoders, auto } => self.set_decoders(decoders, auto),
            ClientControl::SelectDisplay { id } => self.select_display(id),
            ClientControl::SelectSecondDisplay { id } => self.select_second_display(id),
            ClientControl::RequestKeyframe => {
                ws_diag::diag!("media_event", "browser_control_keyframe_request");
                if let Some(v) = self.live.as_ref().and_then(|l| l.video.as_ref()) {
                    self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    v.pipeline.request_keyframe();
                }
                // A restart now would settle for whichever monitor woke first.
                if self.waking.is_none() && self.browser_asks_stalled(Instant::now()) {
                    tracing::warn!("the browser keeps asking for a keyframe; restarting video");
                    ws_diag::diag!("media_event", "stalled_restart");
                    if let Err(e) = self.start_video() {
                        tracing::error!("video: {e}");
                        self.error(format!("could not restart video: {e}"));
                    }
                    self.display_changed();
                }
            }
            ClientControl::SetVideoConfig { config } => self.set_video_config(config.clamped()),
            ClientControl::SetAudioConfig {
                bitrate_kbps,
                frame_ms,
            } => self.set_audio_config(bitrate_kbps, frame_ms),
            ClientControl::SetMicEnabled { enabled } => {
                if enabled && self.opts.mic_device.is_none() {
                    self.reply(HostControl::MicUnavailable {
                        message: "the host has the mic turned off (--no-mic)".into(),
                    });
                    return;
                }
                self.mic_enabled = enabled;
                if enabled {
                    self.start_mic();
                } else if let Some(mic) = self.live.as_mut().and_then(|l| l.mic.take()) {
                    drop_blocking(mic);
                }
            }
            ClientControl::RequestFile { id } => self.to_files(FileMsg::Request(id)),
            ClientControl::FileAck { id, received } => self.to_files(FileMsg::Ack { id, received }),
            ClientControl::CancelFile { id } => self.to_files(FileMsg::Cancel(id)),
            ClientControl::UploadFile { id, name, size } => {
                self.to_uploads(UploadMsg::Offer { id, name, size })
            }
            ClientControl::CancelUpload { id } => self.to_uploads(UploadMsg::Cancel(id)),
            ClientControl::SetCursorPositions { enabled } => {
                self.cursor_target.send_if_modified(|t| {
                    let changed = t.positions != enabled;
                    t.positions = enabled;
                    changed
                });
            }
            ClientControl::ClientStats(c) => {
                let redundant = self.audio_redundant.load(Ordering::Relaxed);
                if let (Some(live), Some(audio)) = (&mut self.live, &c.audio) {
                    let sums = live.audio_health.report(Instant::now(), audio, redundant);
                    if let Some(sums) = sums {
                        log_audio_trouble(&sums);
                    }
                }
                let finite = |v: f32, max: f32| {
                    if v.is_finite() {
                        v.clamp(0.0, max)
                    } else {
                        0.0
                    }
                };
                self.client_stats = Some((
                    ClientStats {
                        fps: finite(c.fps, 1000.0),
                        decode_ms: c.decode_ms.map(|d| finite(d, 10_000.0)),
                        dropped: c.dropped.min(10_000),
                        freezes: c.freezes.min(10_000),
                        hidden: c.hidden,
                        // Only for the log.
                        audio: None,
                    },
                    Instant::now(),
                ));
            }
            ClientControl::Ping { client_time_ms } => {
                self.reply(HostControl::Pong { client_time_ms });
            }
            ClientControl::SecureAttention => {
                if let Err(e) = crate::sas::request() {
                    self.error(e);
                }
            }
            ClientControl::UpdateHost => self.update_host(),
            ClientControl::SetClipboard { text } => self.set_clipboard(text),
        }
    }

    fn set_clipboard(&self, text: String) {
        let Some(clipboard) = &self.clipboard else {
            return self.reply(HostControl::ClipboardSet { ok: false });
        };
        let tx = self.control_tx.clone();
        clipboard.set(text, move |ok| {
            let _ = tx.try_send(HostControl::ClipboardSet { ok });
        });
    }

    fn update_host(&self) {
        let Some(log) = &self.opts.update_log else {
            self.error(
                "updating from the browser is off on the host: turn on \"let the browser \
                 update and restart this host\" in the tray app's settings \
                 (--allow-remote-update)"
                    .into(),
            );
            return;
        };
        let tx = self.control_tx.clone();
        let events = self.host_events.clone();
        let done = move |state, message: String| {
            let _ = events.send(Event::Update(format!("update: {message}")));
            let _ = tx.try_send(HostControl::UpdateStatus { state, message });
        };
        match update::start(log, done) {
            Ok(message) => {
                let _ = self.host_events.send(Event::Update(
                    "a browser started an update; the host restarts when the build is done".into(),
                ));
                self.reply(HostControl::UpdateStatus {
                    state: UpdateState::Started,
                    message,
                });
            }
            Err(e) => self.error(e),
        }
    }

    fn to_files(&self, msg: FileMsg) {
        if let Some(t) = &self.transfers {
            t.files.send(msg);
        }
    }

    fn to_uploads(&self, msg: UploadMsg) {
        if let Some(t) = &self.transfers {
            t.uploads.send(msg);
        }
    }

    fn file_command(&self, cmd: FileCommand) {
        match (&self.transfers, &self.live) {
            (Some(t), Some(_)) => t.files.send(FileMsg::Command(cmd)),
            (Some(t), None) if matches!(cmd, FileCommand::Stop(_)) => {
                t.files.send(FileMsg::Command(cmd))
            }
            _ => {
                if matches!(cmd, FileCommand::Share(_)) {
                    let _ = self.host_events.send(Event::Error(
                        "no browser is connected: connect one, then share the file".into(),
                    ));
                }
            }
        }
    }

    fn set_audio_config(&mut self, kbps: Option<u32>, frame_ms: Option<u32>) {
        let frame_ms = frame_ms.unwrap_or(self.opts.audio_frame_ms);
        if !ws_audio::FRAME_MS.contains(&frame_ms) {
            self.error(format!("audio frames are 10 or 20 ms, not {frame_ms}"));
            return;
        }
        let kbps = kbps.unwrap_or(self.opts.audio_kbps).clamp(32, 510);
        self.audio = (kbps, frame_ms);
        if let Some(capture) = self.live.as_ref().and_then(|l| l.audio.as_ref()) {
            platform::set_audio(capture, kbps * 1000, frame_ms);
        }
        tracing::info!(kbps, frame_ms, "game audio");
    }

    fn send_displays(&mut self) {
        let displays = ws_capture::list_displays().unwrap_or_else(|e| {
            tracing::debug!("list displays: {e}");
            Vec::new()
        });
        self.absent.seen(&displays);
        let active = pick_display(&displays, self.display).map(|d| d.id);
        let second = self.second.filter(|id| Some(*id) != active);
        self.reply(HostControl::Displays {
            displays,
            active,
            second,
        });
    }

    /// Points input (and pointer positions) at the streamed display's current position and size.
    fn refresh_input_rect(&mut self) {
        let Some(info) = self.chosen_display() else {
            return;
        };
        if let Some(input) = self.live.as_ref().and_then(|l| l.input.as_ref()) {
            input.set_display(0, rect(&info));
            if let Some(second) = self.second_display() {
                input.set_display(1, rect(&second));
            }
        }
        self.set_display_origin(&info);
    }

    fn set_display_origin(&mut self, info: &DisplayInfo) {
        let origin = (info.x, info.y);
        self.display_origin = origin;
        self.cursor_target.send_if_modified(|t| match t.origin {
            Some(o) if o != origin => {
                t.origin = Some(origin);
                true
            }
            _ => false,
        });
    }

    fn set_host_resolution(&mut self, width: u32, height: u32) {
        if !self.opts.allow_resolution_change {
            self.error(
                "the host doesn't allow changing its resolution; \
                 start it with --allow-resolution-change"
                    .into(),
            );
            return;
        }
        if self.live.is_none() {
            return;
        }
        if self.mode_busy
            || self
                .last_mode_change
                .is_some_and(|t| t.elapsed() < MIN_RESTART_GAP)
        {
            self.error("the host resolution is still changing; try again in a moment".into());
            return;
        }
        // Until the chosen display is back, another would be changed in its place; with none chosen,
        // the wait decides which one it is.
        if self.waking.is_some()
            && (self.display.is_none()
                || !block_in_place(ws_capture::list_displays)
                    .is_ok_and(|d| wake::listed(&d, &[self.display])))
        {
            self.error("the monitors are still waking; try again in a moment".into());
            return;
        }
        let Some(id) = self.chosen_display().map(|d| d.id) else {
            self.error("no display to change".into());
            return;
        };
        self.mode_busy = true;
        let (tx, session) = (self.later_tx.clone(), self.session);
        tokio::spawn(async move {
            let result =
                tokio::task::spawn_blocking(move || platform::set_display_mode(id, width, height))
                    .await
                    .unwrap_or_else(|e| Err(ws_capture::CaptureError::Platform(e.to_string())));
            let _ = tx
                .send(Later::ModeSet {
                    session,
                    id,
                    result,
                })
                .await;
        });
    }

    fn mode_set(
        &mut self,
        session: u64,
        id: DisplayId,
        result: ws_capture::Result<ws_capture::ModeChange>,
    ) {
        self.mode_busy = false;
        self.last_mode_change = Some(Instant::now());
        match result {
            Ok(change) => {
                if change.changed {
                    self.changed_modes.add(id);
                }
                if session != self.session {
                    // The browser left meanwhile.
                    self.restore_host_resolution();
                    return;
                }
                tracing::info!(
                    display = id.0,
                    change.width,
                    change.height,
                    "host resolution matched to the browser"
                );
                self.refresh_input_rect();
                self.send_displays();
                let tx = self.later_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(MIN_RESTART_GAP).await;
                    let _ = tx.send(Later::ModeSettled { session }).await;
                });
            }
            Err(e) => {
                tracing::warn!(display = id.0, "change resolution: {e}");
                if session == self.session {
                    self.error(format!("could not change the host resolution: {e}"));
                }
            }
        }
    }

    /// Puts changed displays back, off the event loop.
    fn restore_host_resolution(&mut self) {
        let ids = self.changed_modes.take();
        if ids.is_empty() {
            return;
        }
        self.last_mode_change = Some(Instant::now());
        let (tx, session) = (self.later_tx.clone(), self.session);
        tokio::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || restore_modes(ids)).await;
            let _ = tx.send(Later::ModeSettled { session }).await;
        });
    }

    fn later(&mut self, later: Later) {
        match later {
            Later::Rebuild { session } => {
                if session == self.session
                    && std::mem::take(&mut self.rebuild_pending)
                    && self.live.as_ref().is_some_and(|l| l.video.is_some())
                {
                    self.rebuild();
                }
            }
            Later::ModeSet {
                session,
                id,
                result,
            } => self.mode_set(session, id, result),
            Later::ModeSettled { session } => {
                if session == self.session && self.live.is_some() {
                    block_in_place(|| self.refresh_input_rect());
                    self.send_displays();
                }
            }
            Later::ParkExpire { session } => {
                if session == self.session && self.live.is_none() {
                    if let Some(parked) = self.parked.take() {
                        drop_blocking(parked);
                        tracing::info!("nobody came back; capture stopped");
                    }
                }
            }
            Later::WakeTick { session } => {
                if session == self.session && self.live.is_some() {
                    self.wake_tick();
                }
            }
            Later::TransfersExpire { peer } => {
                if peer == self.peer && self.live.is_none() && self.transfers.take().is_some() {
                    tracing::info!("connection still down; file transfers ended");
                }
            }
        }
    }

    fn set_video_config(&mut self, mut config: VideoConfig) {
        if self
            .codec_choice_for(&config, &self.refused_codecs)
            .is_some_and(|c| c.auto)
        {
            config.codec = self.config.codec;
        }
        if (config.width, config.height) != (self.config.width, self.config.height) {
            self.autoscale.reset();
            self.bottleneck.reset();
        }
        let same_but_bitrate = VideoConfig {
            bitrate_kbps: self.config.bitrate_kbps,
            min_scale_percent: self.config.min_scale_percent,
            ..config.clone()
        } == self.config;
        let video_running = self.live.as_ref().is_some_and(|l| l.video.is_some());
        if same_but_bitrate || !video_running {
            let bitrate_changed = config.bitrate_kbps != self.config.bitrate_kbps;
            self.config = config;
            if bitrate_changed {
                self.set_ceiling();
                self.apply_bitrate(true);
            }
            let c = &self.config;
            let above_floor =
                self.autoscale
                    .limit(Instant::now(), c.width, c.height, c.min_scale_percent);
            if above_floor.is_some() && video_running {
                self.request_rebuild();
            }
            self.display_changed();
            return;
        }
        self.config = config;
        let c = &self.config;
        self.autoscale
            .limit(Instant::now(), c.width, c.height, c.min_scale_percent);
        self.set_ceiling();
        self.request_rebuild();
    }

    /// Records a browser keyframe request; true once it has asked [`STALL_ASKS`] times within
    /// [`STALL_WINDOW`] with no restart between.
    fn browser_asks_stalled(&mut self, now: Instant) -> bool {
        self.browser_asks
            .retain(|t| now.duration_since(*t) < STALL_WINDOW);
        self.browser_asks.push(now);
        if self.browser_asks.len() < STALL_ASKS {
            return false;
        }
        self.browser_asks.clear();
        self.stall_restarts
            .retain(|t| now.duration_since(*t) < STALL_BACKOFF);
        if self.stall_restarts.len() >= STALL_RESTARTS {
            tracing::warn!(
                "the browser's video is still stalled after restarts; not restarting again for now"
            );
            return false;
        }
        self.stall_restarts.push(now);
        true
    }

    /// Rebuilds the pipeline now, or once [`MIN_RESTART_GAP`] after the last rebuild if that was
    /// too recent.
    fn request_rebuild(&mut self) {
        if let Some(wait) = self
            .last_restart
            .and_then(|t| MIN_RESTART_GAP.checked_sub(t.elapsed()))
        {
            if !self.rebuild_pending {
                self.rebuild_pending = true;
                let (tx, session) = (self.later_tx.clone(), self.session);
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let _ = tx.send(Later::Rebuild { session }).await;
                });
            }
            return;
        }
        self.rebuild();
    }

    /// Restarts the pipeline with the current config.
    fn rebuild(&mut self) {
        if self.resize_in_place() {
            self.sync_second();
            self.display_changed();
            return;
        }
        if let Err(e) = self.start_video() {
            tracing::error!("video: {e}");
            self.error(format!("could not apply video settings: {e}"));
            return;
        }
        self.display_changed();
    }

    /// Applies a change of stream size alone to the running pipeline without restarting it: no new
    /// capture thread, device or encoder session.
    fn resize_in_place(&mut self) -> bool {
        let codec = self.streaming_codec();
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        let Some(live) = &mut self.live else {
            return false;
        };
        let Some(video) = &mut live.video else {
            return false;
        };
        let ignoring_size = |c: &VideoConfig| VideoConfig {
            width: 0,
            height: 0,
            bitrate_kbps: 0,
            ..c.clone()
        };
        let wanted = VideoConfig {
            codec: codec.unwrap_or(self.config.codec),
            ..self.config.clone()
        };
        if codec.is_none() || ignoring_size(&wanted) != ignoring_size(&video.config) {
            return false;
        }
        if let Err(e) = block_in_place(|| video.pipeline.resize(width, height)) {
            tracing::warn!("resize to {width}x{height} failed: {e}; restarting video");
            return false;
        }
        video.config.width = width;
        video.config.height = height;
        self.last_restart = Some(Instant::now());
        tracing::info!(width, height, "stream resized");
        ws_diag::diag!("streaming", "resized={width}x{height}");
        true
    }

    fn select_display(&mut self, id: DisplayId) {
        let displays = ws_capture::list_displays().unwrap_or_default();
        let Some(info) = displays.iter().find(|d| d.id == id) else {
            self.error(format!("display {} not found", id.0));
            return;
        };
        if let Some(live) = &self.live {
            if let Some(video) = &live.video {
                if let Err(e) = block_in_place(|| video.pipeline.select_display(id)) {
                    tracing::error!("select display {}: {e}", id.0);
                    self.error(format!("could not switch display: {e}"));
                    return;
                }
            }
            if let Some(input) = &live.input {
                input.set_display(0, rect(info));
            }
        }
        let info = info.clone();
        self.set_display_origin(&info);
        // Picking the display the second stream shows swaps them.
        if self.second == Some(id) {
            self.second = self.display.filter(|old| *old != id);
            self.second_changed();
        }
        self.display = Some(id);
        tracing::info!(display = id.0, "display selected");
        self.display_changed();
        self.sync_second();
    }

    /// The display the second stream shows, if one is chosen, exists and is not the one the first
    /// stream shows.
    fn second_display(&self) -> Option<DisplayInfo> {
        let wanted = self.second?;
        let displays = ws_capture::list_displays().ok()?;
        let main = pick_display(&displays, self.display)?.id;
        displays
            .into_iter()
            .find(|d| d.id == wanted && d.id != main)
    }

    fn second_changed(&self) {
        self.set_ceiling();
        self.reply(HostControl::SecondDisplay { id: self.second });
    }

    fn select_second_display(&mut self, id: Option<DisplayId>) {
        if let Some(id) = id {
            let displays = ws_capture::list_displays().unwrap_or_default();
            if !displays.iter().any(|d| d.id == id) {
                self.error(format!("display {} not found", id.0));
                return;
            }
            if self.display.is_some_and(|main| main == id)
                || pick_display(&displays, self.display).is_some_and(|d| d.id == id)
            {
                self.error("the second monitor must be a different display".into());
                return;
            }
        }
        self.second = id;
        self.second_changed();
        if id.is_none() {
            self.stop_second();
        }
        self.sync_second();
        self.apply_bitrate(true);
    }

    /// Stops the second stream's capture, leaving the choice of display.
    fn stop_second(&mut self) {
        let Some(live) = &mut self.live else { return };
        if let Some(second) = live.second.take() {
            self.transport.clear_video_sink(1);
            drop_blocking(second.video);
        }
    }

    /// Makes the second stream match the choice and the first stream: off when none is chosen,
    /// resized in place when only the scale changed, and started afresh when its display or the
    /// codec changed.
    fn sync_second(&mut self) {
        let Some(second) = self.second_display() else {
            self.stop_second();
            return;
        };
        let Some(main_info) = self.chosen_display() else {
            return;
        };
        let Some(live) = &self.live else { return };
        let Some(main) = &live.video else { return };
        let main_config = main.config.clone();
        let follow = |width, height| {
            scale::follow_size(
                (width, height),
                (main_info.width, main_info.height),
                (second.width, second.height),
            )
        };
        let (width, height) = follow(main_config.width, main_config.height);
        if let Some(running) = &live.second {
            let alike = running.display == second.id
                && running.video.config.codec == main_config.codec
                && VideoConfig {
                    width: 0,
                    height: 0,
                    bitrate_kbps: 0,
                    ..running.video.config.clone()
                } == VideoConfig {
                    width: 0,
                    height: 0,
                    bitrate_kbps: 0,
                    ..main_config.clone()
                };
            if alike {
                if (running.video.config.width, running.video.config.height) == (width, height) {
                    return;
                }
                if block_in_place(|| running.video.pipeline.resize(width, height)).is_ok() {
                    if let Some(live) = &mut self.live {
                        if let Some(s) = &mut live.second {
                            s.video.config.width = width;
                            s.video.config.height = height;
                        }
                    }
                    self.apply_bitrate(true);
                    return;
                }
            }
        }
        self.stop_second();
        let max = follow(self.config.width, self.config.height);
        let config = VideoConfig {
            width,
            height,
            ..main_config
        };
        let (tx, rx) = mpsc::channel(FRAME_QUEUE);
        let backlog = self.transport.send_backlog(1);
        let started =
            block_in_place(|| VideoPipeline::start(second.id, config.clone(), max, tx, backlog));
        let pipeline = match started {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("second display {}: {e}", second.id.0);
                self.error(format!("could not stream the second monitor: {e}"));
                self.second = None;
                self.second_changed();
                return;
            }
        };
        if self.live.is_none() {
            return;
        }
        self.attach_video(1, &pipeline);
        self.generation += 1;
        let generation = self.generation;
        tokio::spawn(forward_video(
            rx,
            self.transport.clone(),
            None,
            self.stopped_tx.clone(),
            generation,
            1,
        ));
        if let Some(live) = &mut self.live {
            if let Some(input) = &live.input {
                input.set_display(1, rect(&second));
            }
            live.second = Some(Second {
                video: Video {
                    pipeline,
                    generation,
                    config: config.clone(),
                },
                display: second.id,
                bitrate_kbps: 0,
            });
        }
        tracing::info!(
            display = second.id.0,
            ?config,
            "streaming the second monitor"
        );
        ws_diag::diag!(
            "streaming",
            "second display={} config={config:?}",
            second.id.0
        );
        self.apply_bitrate(true);
    }

    fn display_changed(&self) {
        if let Some(id) = self.display {
            let choice = self.codec_choice();
            self.reply(HostControl::DisplayChanged {
                id,
                config: VideoConfig {
                    codec: choice.map_or(self.config.codec, |c| c.codec),
                    ..self.config.clone()
                },
                auto_codec: choice.is_some_and(|c| c.auto),
            });
        }
    }

    /// The codec the stream runs (or will run) in: see [`codec::stream_codec`].
    fn streaming_codec(&self) -> Option<VideoCodec> {
        self.codec_choice().map(|c| c.codec)
    }

    fn codec_choice(&self) -> Option<CodecChoice> {
        self.codec_choice_for(&self.config, &self.refused_codecs)
    }

    /// The codec choice for `config`, with `refused` as the codecs this PC failed to encode.
    fn codec_choice_for(
        &self,
        config: &VideoConfig,
        refused: &[VideoCodec],
    ) -> Option<CodecChoice> {
        let accepted = self.codecs.borrow().clone();
        let browser = self.decoders.as_ref().filter(|b| b.auto);
        let encoders = if browser.is_some() {
            ws_capture::encoders()
        } else {
            &[]
        };
        codec::stream_codec(config, accepted.as_deref(), refused, browser, encoders)
    }

    /// What to try when this PC failed to encode `refused`: the next automatic choice, or H.264 if
    /// the browser takes it.
    fn fallback_codec(&self, choice: CodecChoice, refused: VideoCodec) -> Option<VideoCodec> {
        let fallback = if choice.auto {
            let mut without = self.refused_codecs.clone();
            without.push(refused);
            self.codec_choice_for(&self.config, &without)
                .map(|c| c.codec)
        } else {
            let accepted = self.codecs.borrow().clone();
            accepted
                .is_none_or(|a| a.contains(&VideoCodec::H264))
                .then_some(VideoCodec::H264)
        };
        fallback.filter(|&c| c != refused)
    }

    /// Takes the browser's decoders; restarts the video when the codec to stream changed. Turning
    /// `auto` off keeps the codec streaming now until the browser sets one.
    fn set_decoders(&mut self, decoders: Vec<DecoderSupport>, auto: bool) {
        let was_auto = self.decoders.as_ref().is_some_and(|b| b.auto);
        if was_auto && !auto {
            if let Some(codec) = self.streaming_codec() {
                self.config.codec = codec;
            }
        }
        if auto {
            block_in_place(ws_capture::encoders);
        }
        self.decoders = Some(BrowserDecoders { decoders, auto });
        let choice = self.codec_choice();
        if auto {
            tracing::info!(?choice, "the browser leaves the codec to the host");
        }
        let running = self
            .live
            .as_ref()
            .and_then(|l| l.video.as_ref())
            .map(|v| v.config.codec);
        if running.is_some() && running != choice.map(|c| c.codec) {
            self.request_rebuild();
        } else {
            self.display_changed();
        }
    }

    fn error(&self, message: String) {
        self.reply(HostControl::Error { message });
    }

    fn reply(&self, msg: HostControl) {
        if self.control_tx.try_send(msg).is_err() {
            tracing::warn!("control queue full; dropping reply");
        }
    }

    async fn send_control(&mut self, msg: HostControl) {
        if !self.control_open {
            if self.unsent.len() < UNSENT_MAX {
                self.unsent.push(msg);
            }
            return;
        }
        let json = match serde_json::to_vec(&msg) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("encode control message: {e}");
                return;
            }
        };
        match self
            .transport
            .send_data(channels::CONTROL, false, json)
            .await
        {
            Ok(true) => {}
            Ok(false) => tracing::warn!("control channel full; dropped {}", describe_host(&msg)),
            Err(e) => tracing::debug!("control message not sent: {e}"),
        }
    }
}

/// A short name for an event, for the diagnostic log.
fn event_name(ev: &TransportEvent) -> &'static str {
    match ev {
        TransportEvent::Connected => "connected",
        TransportEvent::Disconnected => "disconnected",
        TransportEvent::KeyframeNeeded(_) => "keyframe_needed",
        TransportEvent::FramesLost(..) => "frames_lost",
        TransportEvent::TargetBitrate(_) => "target_bitrate",
        TransportEvent::Data { .. } => "data",
        TransportEvent::MicAudio(_) => "mic_audio",
        TransportEvent::Stats(_) => "stats",
        TransportEvent::ChannelOpen(_) => "channel_open",
        TransportEvent::ChannelClosed(_) => "channel_closed",
        TransportEvent::ChannelLow(_) => "channel_low",
    }
}

/// Takes frames from a capture pipeline to the transport as video stream `lane`.
async fn forward_video(
    mut frames: mpsc::Receiver<EncodedFrame>,
    transport: Transport,
    sent: Option<Arc<Mutex<SentFrames>>>,
    stopped: mpsc::Sender<u64>,
    generation: u64,
    lane: u8,
) {
    while let Some(mut frame) = frames.recv().await {
        ws_diag::diag!(
            "handoff",
            "lane={lane} idx={} since_enc_ms={:.2}",
            frame.frame_index,
            ws_proto::mono_now().saturating_sub(frame.encode_done_time) as f64 / 1000.0
        );
        if let Some(sent) = &sent {
            let mut sent = sent.lock().expect("sent stats lock");
            sent.add(&frame);
        }
        frame.lane = lane;
        transport.send_video(frame);
    }
    tokio::time::sleep(VIDEO_RESTART_DELAY).await;
    let _ = stopped.send(generation).await;
}

async fn forward_audio(mut packets: mpsc::Receiver<ws_proto::AudioPacket>, transport: Transport) {
    while let Some(packet) = packets.recv().await {
        transport.send_audio(packet);
    }
}

/// Joins whatever threads `value` owns without stalling other tasks on this worker.
fn drop_blocking<T>(value: T) {
    block_in_place(|| drop(value));
}

fn pick_display(displays: &[DisplayInfo], wanted: Option<DisplayId>) -> Option<&DisplayInfo> {
    wanted
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .or_else(|| displays.iter().find(|d| d.primary))
        .or_else(|| displays.first())
}

fn rect(d: &DisplayInfo) -> DisplayRect {
    DisplayRect {
        left: d.x,
        top: d.y,
        width: d.width as i32,
        height: d.height as i32,
    }
}

/// Whether moving the encoder from `current` to `target` kbps is worth a reconfigure.
fn worth_changing(current: u32, target: u32) -> bool {
    let step = if target < current {
        BITRATE_STEP_DOWN
    } else {
        BITRATE_STEP_UP
    };
    f64::from(target.abs_diff(current)) >= f64::from(current) * step
}

fn follow_redundancy(flag: &AtomicBool, stats: &TransportStats) {
    flag.store(stats.redundant_audio, Ordering::Relaxed);
}

/// Encoder bitrate for a bandwidth estimate, capped by the configured rate.
fn target_kbps(bwe_bps: u64, max_kbps: u32) -> u32 {
    let kbps = (bwe_bps as f64 * BWE_HEADROOM / 1000.0) as u64;
    (kbps.min(u64::from(max_kbps)) as u32).max(MIN_KBPS)
}

/// The PC's name for the page, `web-stream host` when the environment has none.
fn computer_name() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|n| n.trim().chars().take(64).collect::<String>())
        .find(|n| !n.is_empty())
        .unwrap_or_else(|| "web-stream host".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_capture_follows_whether_the_transport_sends_audio_twice() {
        let flag = AtomicBool::new(false);
        // Loss alone does not count: the transport knows whether the receiver takes RED.
        let mut stats = TransportStats {
            egress_loss: Some(0.2),
            ..Default::default()
        };
        follow_redundancy(&flag, &stats);
        assert!(!flag.load(Ordering::Relaxed));
        stats.redundant_audio = true;
        follow_redundancy(&flag, &stats);
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn clipboard_text_is_not_logged() {
        let secret = "hunter2-correct-horse";
        let c = super::describe_client(&ClientControl::SetClipboard {
            text: secret.into(),
        });
        assert!(!c.contains(secret) && c.contains("21 bytes"), "{c}");
        let h = super::describe_host(&HostControl::Clipboard {
            text: secret.into(),
        });
        assert!(!h.contains(secret) && h.contains("21 bytes"), "{h}");
        assert!(super::describe_client(&ClientControl::ListDisplays).contains("ListDisplays"));
    }

    use super::*;

    #[test]
    fn a_frame_held_by_the_pacer_does_not_count_against_the_encoder() {
        let frame = EncodedFrame {
            lane: 0,
            display: DisplayId(0),
            codec: VideoCodec::H264,
            frame_index: 0,
            keyframe: false,
            recovers_from: None,
            capture_time: 1_000_000,
            encode_start_time: 1_200_000,
            encode_done_time: 1_204_000,
            width: 1920,
            height: 1080,
            data: Default::default(),
        };
        let mut sent = SentFrames::default();
        sent.add(&frame);
        assert_eq!(sent.encode_micros, 204_000);
        assert_eq!(sent.encoder_micros, 4_000);
        let host = bottleneck::HostSample {
            fps_target: 60,
            fps: 5.0,
            encode_ms: sent.encoder_micros as f32 / 1000.0,
            dropped: 0,
            loss: None,
        };
        let mut b = Bottleneck::default();
        let t = Instant::now();
        for i in 1..=10 {
            let out = b.update(t + Duration::from_secs(i), host, None, 2560, 1440, 0, 0);
            assert_eq!(out.step, None);
        }
    }

    /// A second of sound with nothing wrong.
    fn good_sound() -> ClientAudio {
        ClientAudio {
            interval_ms: Some(1000),
            concealed_ms: Some(0),
            silent_ms: Some(0),
            events: Some(0),
            discarded: Some(0),
            lost: Some(0),
            inserted_ms: Some(4),
            removed_ms: Some(6),
            buffer_ms: Some(60),
        }
    }

    #[test]
    fn good_sound_is_only_summed() {
        let t = Instant::now();
        let mut h = AudioHealth::new(t);
        for i in 1..=600 {
            let buffer_ms = Some(if i == 1 { 40 } else { 60 });
            let a = ClientAudio {
                buffer_ms,
                ..good_sound()
            };
            assert_eq!(h.report(t + Duration::from_secs(i), &a, false), None);
        }
        assert!(h.counted);
        assert_eq!((h.first_trouble, h.last_trouble), (None, None));
        assert_eq!(h.total.seconds(), 600);
        assert_eq!(h.total.events, Some(0));
        assert_eq!(h.total.inserted_ms, Some(2400));
        assert_eq!(h.total.buffer_min_ms, Some(40));
        assert_eq!(h.total.buffer_avg_ms(), Some(59));
        assert_eq!(h.total.buffer_max_ms, Some(60));
    }

    #[test]
    fn each_kind_of_bad_sound_is_logged() {
        let events = ClientAudio {
            events: Some(1),
            ..good_sound()
        };
        let discarded = ClientAudio {
            discarded: Some(1),
            ..good_sound()
        };
        let stretched = ClientAudio {
            inserted_ms: Some(25),
            ..good_sound()
        };
        // With the 6 ms squeezed, just what a clean link may have.
        let adapted = ClientAudio {
            inserted_ms: Some(24),
            ..good_sound()
        };
        let t = Instant::now();
        for a in [events, discarded, stretched] {
            assert!(AudioHealth::new(t).report(t, &a, false).is_some(), "{a:?}");
        }
        assert_eq!(AudioHealth::new(t).report(t, &adapted, false), None);
    }

    #[test]
    fn second_copies_of_packets_are_not_bad_sound() {
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        let mut h = AudioHealth::new(t);
        let copies = ClientAudio {
            discarded: Some(95),
            ..good_sound()
        };
        for i in 1..=10 {
            assert_eq!(h.report(at(i), &copies, true), None);
        }
        // The browser's count runs behind the switch.
        assert_eq!(h.report(at(11), &copies, false), None);
        assert_eq!(h.report(at(12), &copies, false), None);
        assert_eq!((h.first_trouble, h.last_trouble), (None, None));
        assert_eq!(h.total.discarded, Some(0));
        assert_eq!(h.total.redundant_seconds(), 12);

        let line = h.report(at(13), &copies, false).unwrap();
        // It covers the good report before it too, whose copies are left out.
        assert_eq!((line.discarded, line.redundant_seconds()), (Some(95), 1));
        assert_eq!(h.first_trouble, Some(Duration::from_secs(13)));
        assert_eq!(h.total.discarded, Some(95));
        assert_eq!(h.total.redundant_seconds(), 12);
    }

    #[test]
    fn gaps_and_stretching_count_while_audio_is_sent_twice() {
        let t = Instant::now();
        let gap = ClientAudio {
            events: Some(1),
            discarded: Some(95),
            ..good_sound()
        };
        let line = AudioHealth::new(t).report(t, &gap, true).unwrap();
        assert_eq!((line.events, line.discarded), (Some(1), Some(0)));
        assert_eq!(line.redundant_seconds(), 1);
        let stretched = ClientAudio {
            removed_ms: Some(40),
            ..good_sound()
        };
        assert!(AudioHealth::new(t).report(t, &stretched, true).is_some());
    }

    #[test]
    fn a_line_has_the_loss_counted_just_before_the_gap() {
        let t = Instant::now();
        let mut h = AudioHealth::new(t);
        let lost = |n| ClientAudio {
            lost: Some(n),
            ..good_sound()
        };
        assert_eq!(h.report(t + Duration::from_secs(1), &lost(50), false), None);
        assert_eq!(h.report(t + Duration::from_secs(2), &lost(3), false), None);
        let gap = ClientAudio {
            events: Some(1),
            concealed_ms: Some(30),
            ..good_sound()
        };
        let line = h.report(t + Duration::from_secs(3), &gap, false).unwrap();
        assert_eq!(line.seconds(), 2);
        assert_eq!((line.lost, line.concealed_ms), (Some(3), Some(30)));
        assert_eq!(h.total.lost, Some(53));
    }

    #[test]
    fn a_bad_link_does_not_flood_the_log() {
        let t = Instant::now();
        let mut h = AudioHealth::new(t);
        let bad = ClientAudio {
            events: Some(2),
            ..good_sound()
        };
        let mut lines = Vec::new();
        for i in 1..=8 {
            let a = if i < 8 { bad.clone() } else { good_sound() };
            if let Some(line) = h.report(t + Duration::from_secs(i), &a, false) {
                lines.push((i, line.events));
            }
        }
        assert_eq!(lines, [(1, Some(2)), (6, Some(10))]);
        assert_eq!(h.first_trouble, Some(Duration::from_secs(1)));
        assert_eq!(h.last_trouble, Some(Duration::from_secs(7)));
        // The rest waits its turn, and comes out though the sound is good again.
        for i in 9..=10 {
            let line = h.report(t + Duration::from_secs(i), &good_sound(), false);
            assert_eq!(line, None);
        }
        let line = h.report(t + Duration::from_secs(11), &good_sound(), false);
        assert_eq!(line.unwrap().events, Some(2));
        assert_eq!(h.total.events, Some(14));
    }

    #[test]
    fn a_counter_the_browser_lacks_is_not_a_zero() {
        let t = Instant::now();
        let mut h = AudioHealth::new(t);
        let no_counters = ClientAudio {
            interval_ms: Some(1000),
            ..Default::default()
        };
        assert_eq!(h.report(t, &no_counters, false), None);
        assert!(!h.counted);
        let some = ClientAudio {
            events: Some(1),
            ..no_counters
        };
        let line = h.report(t, &some, false).unwrap();
        assert_eq!((line.events, line.discarded), (Some(1), None));
        assert_eq!(line.buffer_avg_ms(), None);
    }

    #[test]
    fn absurd_sound_figures_are_capped() {
        let t = Instant::now();
        let mut h = AudioHealth::new(t);
        let absurd = ClientAudio {
            interval_ms: Some(u32::MAX),
            concealed_ms: Some(u32::MAX),
            silent_ms: Some(u32::MAX),
            events: Some(u32::MAX),
            discarded: Some(u32::MAX),
            lost: Some(u32::MAX),
            inserted_ms: Some(u32::MAX),
            removed_ms: Some(u32::MAX),
            buffer_ms: Some(u32::MAX),
        };
        let line = h.report(t, &absurd, false).unwrap();
        assert_eq!(line.events, Some(u64::from(AUDIO_FIGURE_MAX)));
        assert_eq!(line.buffer_max_ms, Some(AUDIO_FIGURE_MAX));
        h.total.events = Some(u64::MAX);
        h.report(t, &absurd, false);
        assert_eq!(h.total.events, Some(u64::MAX));
    }

    fn display(id: u32, primary: bool) -> DisplayInfo {
        DisplayInfo {
            id: DisplayId(id),
            name: format!("D{id}"),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            primary,
        }
    }

    #[test]
    fn picks_chosen_then_primary_then_first() {
        let ds = [display(0, false), display(1, true), display(2, false)];
        assert_eq!(
            pick_display(&ds, Some(DisplayId(2))).unwrap().id,
            DisplayId(2)
        );
        assert_eq!(
            pick_display(&ds, Some(DisplayId(9))).unwrap().id,
            DisplayId(1)
        );
        assert_eq!(pick_display(&ds, None).unwrap().id, DisplayId(1));
        assert_eq!(pick_display(&ds[..1], None).unwrap().id, DisplayId(0));
        assert!(pick_display(&[], None).is_none());
    }

    #[test]
    fn bitrate_follows_estimate_under_cap() {
        assert_eq!(target_kbps(10_000_000, 20_000), 7_500);
        assert_eq!(target_kbps(100_000_000, 20_000), 20_000);
        assert_eq!(target_kbps(100_000, 20_000), MIN_KBPS);
    }

    #[test]
    fn bitrate_follows_down_sooner_than_up() {
        assert!(!worth_changing(10_000, 10_500));
        assert!(worth_changing(10_000, 11_000));
        assert!(!worth_changing(10_000, 9_900));
        assert!(worth_changing(10_000, 9_800));
    }
}
