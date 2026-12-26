//! Runs the media side of a connection: starts capture, game audio, the mic and input when the
//! transport connects, stops them when it disconnects, and answers the browser's `control`
//! messages.
//!
//! # Time to first frame (GOAL-50 lever L1)
//!
//! Opening the video pipeline (a D3D11 device, the converter, the encoder, desktop duplication)
//! takes a few hundred milliseconds, and it used to start only once the transport connected, so
//! every connection waited for all of it before its first frame. Now the pipeline starts opening
//! as soon as a paired browser's signaling session starts (a new peer connection in
//! [`Signaled::peers`]), off this loop on a blocking thread, while ICE and DTLS run in parallel.
//! Signaling only hands this loop a session after the browser's device token checked out, so
//! nothing is captured or encoded for an unpaired browser (GOAL-50 G-D2). Until the transport
//! connects, the opened pipeline waits like a parked one ([`Parked`]), except that its frames are
//! held back on this side of the transport ([`Gate`]) until it is in use and has produced a
//! keyframe, so nothing leaves the host. It is dropped when the signaling session ends without
//! connecting ([`Peer::live`]), when nobody connects within [`PARK_FOR`] (a backstop for a session
//! that stays open while its peer connection never comes up), or if it stops by itself. On
//! connect it is picked up and asked for a keyframe; a connection that comes up while it is still
//! opening waits for it instead of opening a second one, for at most [`PREWARM_WAIT`]: an open
//! that hangs (a driver stuck in device creation) would otherwise leave that connection, and every
//! later one, waiting for video that never comes. An open that panics reports a failure like one
//! that returns an error ([`open_caught`]), for the same reason. It was opened before the browser's
//! answer said which codecs it takes, so one in a codec the answer turned down, or on a display
//! that is no longer the one to stream, is replaced at once ([`Media::use_prewarmed`]). Game audio
//! starts after the video is in place, so its start-up no longer sits in front of the first frame.
//! The encoder probe runs when the host starts (`ws_capture::warm_encoders`).
//!
//! Video that is ready the moment the transport connects is sent before anything is known about
//! the link. The transport's estimate starts at 10 Mb/s, and on a slower link it takes a few hundred
//! milliseconds of start-up probes, which fill the link's queue, to come down; the old order spent
//! them opening the capture. Video sent along with the probes kept that queue full: at 2 Mb/s the
//! delay stood at 320 ms for up to ten seconds, whatever bitrate the encoder was given, since a busy
//! picture at full size does not compress below the link's rate. So a connection with no recent
//! estimate to start from gets its first picture alone, encoded as if the link were
//! [`OPENING_BPS`], and the frames after it wait ([`VideoPipeline::set_held`]) until an estimate
//! above the first guess says the link is fast, about 100 ms, or for [`OPENING`], when the old order
//! sent its first frame ([`Media::opening`], G-D27).
//!
//! Monitors that are asleep are woken when the transport connects, and video waits for them
//! ([`wake`]). Nothing is opened ahead of the connection unless Windows says the monitors are on,
//! and a connection that has to wait for them drops whatever was opened ahead, so the wait and
//! the display it ends on are those of the old order. Waking the monitors at signaling time
//! instead would move the pointer nudge in front of the connection, a change the user sees, so it
//! is not done here.
//!
//! **Measurement switch:** `WS_G50_TTFF=old` (read once, `ws_capture::ttff_old`) restores the
//! previous order exactly: nothing opens before the transport connects, audio starts before
//! video, and the encoder probe runs inside the first pipeline open. It exists so one binary can
//! run both arms of a paired comparison (GOAL-50 G-D14). The `prewarm` and `media_start` diag lines
//! show which path each connection took; the transport's `first_send` line ends the time to first
//! frame.
//!
//! # Parked video (GOAL-50 lever E11)
//!
//! When a connection drops, its capture and encoder stay open for [`PARK_FOR`], so a browser that
//! comes back has a picture at once. Nobody sees what would be encoded meanwhile, about 30 frames
//! a second on a busy desktop, so encoding is paused ([`VideoPipeline::set_paused`]) and resumes
//! with a keyframe of the newest image on reconnect. Capture goes on, which is what makes that
//! image current. A pipeline opened ahead of a connection is not paused: it is waiting for a
//! browser that is about to connect, and its first frame is to be ready by then.
//!
//! **Measurement switch:** `WS_G50_PARK=old` (read once) keeps parked video encoding, as before.
//! The capture's `encode_pause` diag lines show each pause and resume.
//!
//! # Sessions without picture and sound
//!
//! A phone used as a trackpad asks for neither ([`Peer::no_media`]), to save its data and the PC's
//! work, and so that it also works on a PC that can't encode. The wish comes with signaling, as
//! capture opens before the first `control` message could say so. Such a session opens no capture,
//! encoder or game audio, nor waits for the encoder probe; the monitors are still woken, and input,
//! cursor, clipboard and files work as always. Whatever starts picture or sound on a connection goes
//! through [`Media::start_video`] and [`Media::start_audio`], which check it themselves; the second
//! monitor needs a running picture. [`Media::prewarm`] opens its pipeline without them and has a
//! check of its own ([`Media::why_no_prewarm`]).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::block_in_place;
use ws_audio::{LoopbackConfig, MicConfig, MicReceiver};
use ws_capture::{PipelineStats, VideoPipeline, caps};
use ws_input::DisplayRect;
use ws_proto::lock::IgnorePoison;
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
use crate::sound_share::{self, SoundRate};
use crate::stream_log::{self, StreamLog};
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
/// Increases smaller than this fraction are not passed to the encoder.
const BITRATE_STEP_UP: f64 = 0.1;
/// Decreases follow sooner.
const BITRATE_STEP_DOWN: f64 = 0.02;
const MIN_KBPS: u32 = 500;
/// The same while the video leaves room for game sound (see [`sound_share`]).
const MIN_KBPS_WITH_SOUND: u32 = 300;
/// How long the frames after a new connection's first picture wait at most: about what the old order
/// took to open the capture, by when the start-up probes are over.
const OPENING: Duration = Duration::from_millis(500);
/// The link assumed until then, in bits per second.
const OPENING_BPS: u64 = 2_000_000;
/// Room above the video ceiling the bandwidth estimate may probe for, for game audio and data
/// channels.
const NON_VIDEO_BPS: u64 = 500_000;
/// How far the bandwidth estimate may probe in a session without picture and sound: input and
/// control need next to nothing, and probing costs the phone's data.
const NO_MEDIA_BPS: u64 = 100_000;
/// Replies kept while the `control` channel is not open yet.
const UNSENT_MAX: usize = 16;
/// A `setVideoConfig` that needs a new pipeline waits until the last one is at least this old.
const MIN_RESTART_GAP: Duration = Duration::from_secs(1);
/// The browser asks for a keyframe every 2 s while its video is stalled: this many asks within this
/// window, with no frame decoded in between, restart the video (see [`Stalls`]).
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

/// Also what the network process tells the media process, which can be of another build while the host
/// is updated (see `split.rs`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub count: u64,
    /// The paired device the current one is for.
    pub device: String,
    /// Whether its signaling session is still current. Once it ends, a pipeline opened ahead of
    /// its connection is dropped (see the module docs). Absent from a build that predates it.
    #[serde(default)]
    pub live: bool,
    /// The browser wants no picture and no sound (see the module docs). Absent from a build that
    /// predates it, which only has ordinary sessions.
    #[serde(default)]
    pub no_media: bool,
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
    let Signaled { codecs, peers } = signaled;
    let mut peers_changed = peers.clone();
    let (mut media, queues) = Media::new(transport, opts, codecs, peers, host_events);
    let Queues {
        control: mut control_rx,
        stopped: mut stopped_rx,
        later: mut later_rx,
    } = queues;
    media.clipboard = open_clipboard(&media.opts, &media.control_tx);
    platform::watch_display_state();
    // Off the runtime, so the first connection finds the probe done.
    ws_capture::warm_encoders();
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
            Ok(()) = peers_changed.changed() => media.sync_peer(),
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
    /// The connection has been down for [`PARK_FOR`] since the pipeline of this `generation` was
    /// parked in `session`.
    ParkExpire { session: u64, generation: u64 },
    /// Time to look again for the monitors [`Media::waking`] waits for.
    WakeTick { session: u64 },
    /// A pipeline opened ahead of the connection (see the module docs) is ready, or failed.
    Prewarmed(Box<Prewarmed>),
    /// [`PREWARM_WAIT`] after `session`'s connection started waiting for prewarm `id`.
    PrewarmOverdue { session: u64, id: u64 },
    /// [`OPENING`] after `session`'s connection came up.
    Opened { session: u64 },
}

/// See [`Later::Prewarmed`].
struct Prewarmed {
    /// Matches [`Media::prewarming`].
    id: u64,
    info: DisplayInfo,
    config: VideoConfig,
    frames: mpsc::Receiver<EncodedFrame>,
    result: ws_capture::Result<VideoPipeline>,
    /// How long opening took.
    opened: Duration,
}

/// How long capture and game audio keep running after a connection drops.
const PARK_FOR: Duration = Duration::from_secs(15);

/// Whether parked video stops encoding: yes unless the measurement switch `WS_G50_PARK=old` is
/// set (see the module docs). Read once per process.
fn pause_parked() -> bool {
    static PAUSE: OnceLock<bool> = OnceLock::new();
    *PAUSE.get_or_init(|| {
        let pause = pause_from_switch(std::env::var("WS_G50_PARK").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_PARK old={}", !pause);
        pause
    })
}

/// What [`pause_parked`] says for a value of the switch; anything but `old` is the default.
fn pause_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// How long a connection waits for a pipeline still opening ahead of it before it gives up on that
/// one and opens its own. An open takes a few hundred milliseconds; this leaves room for a slow
/// first open after boot while bounding what a hung one costs.
const PREWARM_WAIT: Duration = Duration::from_secs(5);

/// See [`Media::parked`].
struct Parked {
    video: Video,
    /// The display it captures.
    display: DisplayId,
    /// The rate its encoder runs at.
    bitrate_kbps: u32,
    audio: Option<platform::Loopback>,
    /// Opened ahead of a connection (see the module docs) rather than kept from one: what lets
    /// its frames through once it is in use.
    prewarmed: Option<Gate>,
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
    /// Game sound goes to the browser, or will once it connects.
    game_sound: bool,
    sound_rate: SoundRate,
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
    /// The connection is in its first [`OPENING`] and its estimate is still a guess.
    opening: bool,
    /// The keyframe the transport asks for on connect was already requested when the video opened
    /// ahead of the connection was attached.
    keyframe_covered: bool,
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
    /// dropped, with the video's encoding paused (see the module docs).
    parked: Option<Parked>,
    /// Frames handed to the transport since the last stats report.
    sent: Arc<Mutex<SentFrames>>,
    /// Keyframe requests passed to the encoder since the last stats report.
    keyframe_requests: Arc<AtomicU32>,
    stalls: Stalls,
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
    /// The device the running media was started for.
    live_device: Option<String>,
    peers: PeerCount,
    /// [`Peer::no_media`] of the current peer connection.
    no_media: bool,
    /// The video of the connection still up was opened for the one about to replace it, before that
    /// one's browser said which codecs it takes (see [`Media::switch_media`]).
    opened_early: bool,
    /// Connected and Disconnected events handled, for [`Transport::set_input_sink`].
    transitions: u64,
    /// The pipeline being opened ahead of a connection, if any (see [`Later::Prewarmed`]).
    prewarming: Option<u64>,
    /// Pipelines opened ahead of a connection so far, to tell their results apart.
    prewarms: u64,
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
    stream_log: StreamLog,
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

/// The receiving ends of what [`Media`] sends to its own loop ([`run`]).
struct Queues {
    control: mpsc::Receiver<HostControl>,
    stopped: mpsc::Receiver<u64>,
    later: mpsc::Receiver<Later>,
}

impl Media {
    /// Nothing is opened or woken yet, so a test can have one too.
    fn new(
        transport: Transport,
        opts: MediaOptions,
        codecs: AcceptedCodecs,
        peers: PeerCount,
        host_events: mpsc::UnboundedSender<Event>,
    ) -> (Self, Queues) {
        let (control_tx, control) = mpsc::channel(CONTROL_QUEUE);
        let (stopped_tx, stopped) = mpsc::channel(4);
        let (later_tx, later) = mpsc::channel(8);
        let (cursor_target, _) = watch::channel(CursorTarget::default());
        let media = Self {
            transport,
            config: opts.video.clone(),
            display: opts.display,
            second: None,
            mic_enabled: false,
            audio: (opts.audio_kbps, opts.audio_frame_ms),
            audio_redundant: Arc::default(),
            game_sound: opts.game_audio,
            sound_rate: SoundRate::new(Instant::now()),
            opts,
            control_tx,
            clipboard: None,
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
            opening: false,
            keyframe_covered: false,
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
            live_device: None,
            peers,
            no_media: false,
            opened_early: false,
            transitions: 0,
            sent: Arc::default(),
            keyframe_requests: Arc::default(),
            stalls: Stalls::default(),
            changed_modes: ChangedModes::default(),
            mode_busy: false,
            last_mode_change: None,
            host_events,
            prewarming: None,
            prewarms: 0,
        };
        let queues = Queues {
            control,
            stopped,
            later,
        };
        (media, queues)
    }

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
                // The transport hands these to the video once it is attached, so one that comes as
                // an event is from before that. A prewarmed video was asked for its keyframe when
                // it was attached; asking again would send a second one right behind it.
                if lane == 0 && std::mem::take(&mut self.keyframe_covered) {
                    ws_diag::diag!("media_event", "keyframe_needed lane={lane} covered=true");
                    return;
                }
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
                let sent = std::mem::take(&mut *self.sent.lock().ignore_poison());
                let pipeline = self
                    .lane_video(0)
                    .map(|v| v.pipeline.take_stats())
                    .unwrap_or_default();
                self.log_stream(&s, &sent, pipeline);
                follow_redundancy(&self.audio_redundant, &s);
                self.sound_rate.measure(Instant::now());
                if self.counted_sound().is_some() {
                    self.apply_bitrate(false);
                }
                self.check_scale(&s, &sent);
                self.check_bottleneck(&s, &sent);
                self.report_stats(&s, sent, pipeline);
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
        let started = Instant::now();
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
        let old = ws_capture::ttff_old();
        tracing::info!("browser connected; starting media");
        self.live_device = Some(self.transfer_device.clone());
        self.start_opening();
        // Capture kept from the last connection has gone on counting.
        self.sound_rate.restart(started);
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
        let (parked_video, mut parked_audio) = match parked {
            Some(p) => {
                let chosen = self.chosen_display();
                // Capture that ran while the monitors slept may have moved to another one.
                let video =
                    if self.waking.is_none() && chosen.as_ref().map(|d| d.id) == Some(p.display) {
                        let prewarmed = p.prewarmed.zip(chosen);
                        Some((p.video, p.bitrate_kbps, prewarmed))
                    } else {
                        if p.prewarmed.is_some() {
                            let why = if self.waking.is_some() {
                                "waking"
                            } else {
                                "other_display"
                            };
                            ws_diag::diag!("prewarm", "dropped why={why}");
                        }
                        drop_blocking(p.video);
                        None
                    };
                (video, p.audio)
            }
            None => (None, None),
        };
        // The old order starts game audio first; otherwise it waits until the video is in place.
        let audio = if old {
            self.start_audio(parked_audio.take())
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
            stream_log: StreamLog::new(Instant::now()),
            mic: None,
            bitrate_kbps: self.start_kbps(),
        });
        if self.mic_enabled {
            self.start_mic();
        }
        let early = std::mem::take(&mut self.opened_early);
        let how = if let Some((video, bitrate_kbps, prewarmed)) = parked_video {
            if let Some((gate, info)) = prewarmed {
                if self.use_prewarmed(video, &info, &gate) {
                    "prewarmed"
                } else {
                    "prewarm_outdated"
                }
            } else if early && !prewarm_fits(&video.config, self.wanted_video().as_ref()) {
                // As for a prewarmed one (`Media::use_prewarmed`): at once, not after
                // `MIN_RESTART_GAP`.
                drop_blocking(video);
                self.first_video();
                "early_outdated"
            } else {
                tracing::info!("picking up the running capture");
                self.attach_video(0, &video.pipeline);
                video.pipeline.request_keyframe();
                self.keyframe_covered = !old;
                #[expect(
                    clippy::expect_used,
                    reason = "set a few lines up, and nothing in between clears it"
                )]
                let live = self.live.as_mut().expect("just set");
                live.bitrate_kbps = bitrate_kbps;
                live.video = Some(video);
                self.set_ceiling();
                self.apply_bitrate(true);
                // Last, so the keyframe asked for above is the one the pause ends with, at the
                // bitrate just set. Without a pause (`WS_G50_PARK=old`) this does nothing. Another
                // device than the one that left starts without an estimate, so with a hold.
                if let Some(video) = self.lane_video(0) {
                    if self.opening {
                        video.pipeline.set_held(Some(OPENING));
                    }
                    video.pipeline.set_paused(false);
                }
                if self.video_outdated() {
                    self.request_rebuild();
                }
                self.sync_second();
                "parked"
            }
        } else {
            if no_display && self.waking.is_none() {
                self.wait_for_displays(Wake::new(Instant::now()));
            }
            if self.waking.is_some() {
                // Video starts once the monitors are back (`Media::wake_tick`). A pipeline still
                // opening was opened with the monitors on, but they went off or away since.
                self.drop_prewarm("waking");
                "waking"
            } else if let Some(id) = self.prewarming.filter(|_| !old) {
                // It is attached when it is ready (`Later::Prewarmed`), unless it takes too long.
                let (tx, session) = (self.later_tx.clone(), self.session);
                tokio::spawn(async move {
                    tokio::time::sleep(PREWARM_WAIT).await;
                    let _ = tx.send(Later::PrewarmOverdue { session, id }).await;
                });
                "waiting"
            } else {
                self.first_video();
                if self.no_media { "none" } else { "opened" }
            }
        };
        if !old {
            let audio = self.start_audio(parked_audio);
            if let Some(live) = &mut self.live {
                live.audio = audio;
            }
        }
        ws_diag::diag!(
            "media_start",
            "video={how} ms={:.2} old={old}",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// Game audio: `parked`'s capture set to the current bitrate and frame length, else a new one
    /// unless game audio is off. None in a session without sound.
    fn start_audio(&mut self, parked: Option<platform::Loopback>) -> Option<platform::Loopback> {
        let capture = match audio_start(self.no_media, parked.is_some(), self.opts.game_audio) {
            AudioStart::NoMedia => {
                drop_blocking(parked);
                return None;
            }
            AudioStart::Reuse => parked.inspect(|capture| {
                platform::set_audio(capture, self.audio.0 * 1000, self.audio.1);
            }),
            AudioStart::Open => self.open_audio(),
            AudioStart::Off => None,
        };
        if capture.is_none() && std::mem::take(&mut self.game_sound) {
            // The video, which is running already, need not leave it room.
            self.apply_bitrate(false);
        }
        capture
    }

    fn open_audio(&self) -> Option<platform::Loopback> {
        let (tx, rx) = mpsc::channel(AUDIO_QUEUE);
        let config = LoopbackConfig {
            device: self.opts.audio_device.clone(),
            bitrate: self.audio.0 * 1000,
            frame_ms: self.audio.1,
            redundant: self.audio_redundant.clone(),
        };
        match block_in_place(|| platform::start_loopback(config, tx)) {
            Ok(capture) => {
                let sent = self.sound_rate.counter();
                tokio::spawn(forward_audio(rx, self.transport.clone(), sent));
                Some(capture)
            }
            Err(e) => {
                tracing::warn!("game audio off: {e}");
                None
            }
        }
    }

    /// Starts the video of a new connection.
    fn first_video(&mut self) {
        if let Err(e) = self.start_video() {
            tracing::error!("video: {e}");
            self.error(format!("video is not available: {e}"));
        }
    }

    /// Why [`Media::prewarm`] opens nothing now, if so.
    fn why_no_prewarm(
        &self,
        session_live: bool,
        displays: Option<wake::DisplayState>,
    ) -> Option<PrewarmSkip> {
        prewarm_skip(
            ws_capture::ttff_old(),
            self.live.is_some() || self.parked.is_some() || self.prewarming.is_some(),
            session_live,
            self.no_media,
            displays,
        )
    }

    /// Starts opening the video pipeline for the connection a paired browser's new signaling
    /// session is setting up (see the module docs), unless video is already running or opening,
    /// or the session already ended (`session_live` false).
    fn prewarm(&mut self, session_live: bool) {
        match self.why_no_prewarm(session_live, platform::display_state()) {
            None => {}
            // Both are what happens without the lever, so they are not logged.
            Some(PrewarmSkip::Old | PrewarmSkip::Running) => return,
            Some(why) => {
                ws_diag::diag!("prewarm", "skipped why={}", why.name());
                return;
            }
        }
        let Some(info) = self.chosen_display() else {
            return;
        };
        // The answer's codecs are not known yet: a pick it rules out is replaced on connect
        // (`Media::use_prewarmed`).
        let Some(choice) = self.codec_choice() else {
            return;
        };
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        let bps = opening_estimate(self.estimate_bps(), self.opens_blind());
        let config = VideoConfig {
            codec: choice.codec,
            bitrate_kbps: target_kbps(
                bps,
                1.0,
                codec_kbps(self.config.bitrate_kbps, choice.codec),
                self.counted_sound(),
            ),
            width,
            height,
            ..self.config.clone()
        };
        let (tx, frames) = mpsc::channel(FRAME_QUEUE);
        let backlog = self.transport.send_backlog(0);
        let max = (self.config.width, self.config.height);
        self.prewarms += 1;
        let id = self.prewarms;
        self.prewarming = Some(id);
        ws_diag::diag!(
            "prewarm",
            "start id={id} display={} codec={:?}",
            info.id.0,
            config.codec
        );
        let later = self.later_tx.clone();
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let result =
                open_caught(|| VideoPipeline::start(info.id, config.clone(), max, tx, backlog));
            let ready = Prewarmed {
                id,
                info,
                config,
                frames,
                result,
                opened: started.elapsed(),
            };
            // Dropped (and the pipeline with it) if the host is stopping.
            let _ = later.blocking_send(Later::Prewarmed(Box::new(ready)));
        });
    }

    /// Gives up on the pipeline opened ahead of a connection, whether it is still opening (its
    /// result is dropped when it comes) or parked waiting for the connection.
    fn drop_prewarm(&mut self, why: &str) {
        if let Some(id) = self.prewarming.take() {
            ws_diag::diag!("prewarm", "dropped why={why} id={id}");
        }
        if self.parked.as_ref().is_some_and(|p| p.prewarmed.is_some()) {
            ws_diag::diag!("prewarm", "dropped why={why}");
            if let Some(parked) = self.parked.take() {
                drop_blocking(parked);
            }
        }
    }

    /// Takes a pipeline [`Media::prewarm`] opened: into the connection waiting for it, else parked
    /// until one comes up.
    fn prewarmed(&mut self, ready: Prewarmed) {
        if self.prewarming != Some(ready.id) {
            drop_blocking(ready);
            return;
        }
        self.prewarming = None;
        let Prewarmed {
            id,
            info,
            config,
            frames,
            result,
            opened,
        } = ready;
        let place = prewarm_place(
            self.live.as_ref().map(|l| l.video.is_some()),
            self.parked.is_some(),
        );
        let waiting = place == PrewarmPlace::Live;
        let pipeline = match result {
            Ok(p) => p,
            Err(e) => {
                ws_diag::diag!(
                    "prewarm",
                    "failed id={id} ms={:.2} error={e}",
                    opened.as_secs_f64() * 1000.0
                );
                tracing::debug!("opening video ahead of the connection failed: {e}");
                if waiting {
                    // The usual path, with its codec fallback and its message to the browser.
                    self.first_video();
                }
                return;
            }
        };
        ws_diag::diag!(
            "prewarm",
            "ready id={id} ms={:.2} to={place:?}",
            opened.as_secs_f64() * 1000.0
        );
        if place == PrewarmPlace::Unused {
            drop_blocking(pipeline);
            return;
        }
        let gate = Gate::default();
        self.generation += 1;
        tokio::spawn(forward_video(
            frames,
            self.transport.clone(),
            Some(self.sent.clone()),
            self.stopped_tx.clone(),
            self.generation,
            0,
            Some(gate.clone()),
        ));
        let video = Video {
            pipeline,
            generation: self.generation,
            config,
        };
        if waiting {
            self.use_prewarmed(video, &info, &gate);
            return;
        }
        self.parked = Some(Parked {
            bitrate_kbps: video.config.bitrate_kbps,
            video,
            display: info.id,
            audio: None,
            prewarmed: Some(gate),
        });
        // A backstop: the end of the signaling session drops it sooner (`Media::sync_peer`), but
        // a session can stay open without its peer connection ever coming up.
        let (tx, session, generation) = (self.later_tx.clone(), self.session, self.generation);
        tokio::spawn(async move {
            tokio::time::sleep(PARK_FOR).await;
            let _ = tx
                .send(Later::ParkExpire {
                    session,
                    generation,
                })
                .await;
        });
    }

    /// Streams a pipeline opened ahead of the connection on `info`, as [`Media::start_video`]
    /// would have. `false` if it doesn't stream what the connection wants, most often because the
    /// browser's answer, which came after it started opening, turned its codec down: then it is
    /// dropped and the video opened again at once, as the old order does on connect. Waiting for a
    /// rebuild instead ([`MIN_RESTART_GAP`]) would leave the browser a second of frames the
    /// transport skips for their codec. The same goes for one on a display that is no longer the
    /// one to stream ([`Media::chosen_display`]): the browser may have chosen another while it
    /// opened, and streaming `info` would put that choice back.
    fn use_prewarmed(&mut self, video: Video, info: &DisplayInfo, gate: &Gate) -> bool {
        if self.live.is_none() {
            drop_blocking(video);
            return false;
        }
        // One list for the check and for `absent`: what `chosen_display` would read.
        let displays = block_in_place(ws_capture::list_displays).unwrap_or_default();
        if pick_display(&displays, self.display).map(|d| d.id) != Some(info.id) {
            ws_diag::diag!("prewarm", "dropped why=other_display");
            tracing::debug!(
                "the capture opened for this connection is on another display; opening again"
            );
            drop_blocking(video);
            self.first_video();
            return false;
        }
        if !prewarm_fits(&video.config, self.wanted_video().as_ref()) {
            ws_diag::diag!(
                "prewarm",
                "dropped why=outdated codec={:?} wanted={:?}",
                video.config.codec,
                self.streaming_codec()
            );
            tracing::debug!("the capture opened for this connection doesn't fit it; opening again");
            drop_blocking(video);
            self.first_video();
            return false;
        }
        tracing::info!("picking up the capture opened for this connection");
        self.attach_video(0, &video.pipeline);
        if self.opening {
            video.pipeline.set_held(Some(OPENING));
        }
        gate.open(ws_proto::mono_now());
        video.pipeline.request_keyframe();
        self.keyframe_covered = true;
        let config = video.config.clone();
        self.absent.seen(&displays);
        let Some(live) = &mut self.live else {
            drop_blocking(video);
            return false;
        };
        live.bitrate_kbps = config.bitrate_kbps;
        live.video = Some(video);
        if let Some(input) = &live.input {
            input.set_display(0, rect(info));
        }
        self.last_restart = Some(Instant::now());
        self.display = Some(info.id);
        self.set_display_origin(info);
        tracing::info!(display = info.id.0, ?config, "streaming");
        ws_diag::diag!(
            "streaming",
            "display={} config={config:?} prewarmed=true",
            info.id.0
        );
        self.set_ceiling();
        self.apply_bitrate(false);
        self.sync_second();
        true
    }

    /// What a pipeline opened now would be started with, its bitrate aside; `None` if the browser
    /// accepted none of the codecs the host encodes.
    fn wanted_video(&self) -> Option<VideoConfig> {
        let codec = self.streaming_codec()?;
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        Some(VideoConfig {
            codec,
            width,
            height,
            ..self.config.clone()
        })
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
        // What it did before is not this connection's.
        let _ = pipeline.take_stats();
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
        // Before the video is parked, or it would come back held.
        self.end_opening("disconnected");
        if let Some(bps) = self.last_bwe.take()
            // Not if another device's connection has taken over already (`Media::sync_peer`).
            && self.live_device.as_ref() == Some(&self.transfer_device)
        {
            self.previous_bwe = Some((bps, Instant::now()));
        }
        self.live_device = None;
        self.rebuild_pending = false;
        self.keyframe_covered = false;
        self.waking = None;
        self.autoscale.reset();
        self.bottleneck.reset();
        self.client_stats = None;
        self.stalls.stopped();
        self.session += 1;
        self.keyframe_requests.store(0, Ordering::Relaxed);
        self.transport.clear_video_sink(0);
        self.transport.clear_video_sink(1);
        self.cursor_target.send_replace(CursorTarget::default());
        self.mic_enabled = false;
        self.audio = (self.opts.audio_kbps, self.opts.audio_frame_ms);
        self.audio_redundant.store(false, Ordering::Relaxed);
        self.game_sound = self.opts.game_audio;
        *self.sent.lock().ignore_poison() = SentFrames::default();
        self.transport.clear_input_sink();
        if let Some(old) = self.parked.take() {
            drop_blocking(old);
        }
        if let Some(mut live) = self.live.take() {
            live.audio_health.log_summary();
            if let Some(total) = live.stream_log.total() {
                tracing::info!("stream, whole connection: {total}");
            }
            match (live.video.take(), self.display) {
                (Some(video), Some(display)) => {
                    if pause_parked() {
                        video.pipeline.set_paused(true);
                    }
                    let generation = video.generation;
                    self.parked = Some(Parked {
                        video,
                        display,
                        bitrate_kbps: live.bitrate_kbps,
                        audio: live.audio.take(),
                        prewarmed: None,
                    });
                    let (tx, session) = (self.later_tx.clone(), self.session);
                    tokio::spawn(async move {
                        tokio::time::sleep(PARK_FOR).await;
                        let _ = tx
                            .send(Later::ParkExpire {
                                session,
                                generation,
                            })
                            .await;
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
        let Peer {
            count,
            device,
            live,
            no_media,
        } = self.peers.borrow().clone();
        if !live {
            // Nobody is coming for a pipeline opened ahead of this session's connection.
            self.drop_prewarm("ended");
        }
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
        if no_media != self.no_media {
            self.switch_media(no_media);
        }
        // A paired browser's signaling session is setting up a peer connection.
        self.prewarm(live);
    }

    /// The new peer connection has no picture and sound and the last one had, or the other way
    /// round: brings whatever runs, opens or is parked in line with it.
    fn switch_media(&mut self, no_media: bool) {
        self.no_media = no_media;
        self.set_ceiling();
        // An estimate from under the other ceiling is not one to start from, neither the last
        // connection's nor (`Media::stop`) that of the one still up.
        self.previous_bwe = None;
        self.last_bwe = None;
        self.live_device = None;
        let live = self.live.is_some();
        if live && !no_media {
            // First, as in `Media::start`.
            self.wake_monitors();
        }
        let switch = media_switch(no_media, live, self.waking.is_some());
        self.apply_switch(switch);
    }

    fn apply_switch(&mut self, switch: MediaSwitch) {
        // The connection about to replace this one picks them up.
        self.opened_early = matches!(switch, MediaSwitch::Open | MediaSwitch::OpenAudio);
        match switch {
            MediaSwitch::Drop => {
                self.drop_prewarm("no_media");
                if let Some(parked) = self.parked.take() {
                    drop_blocking(parked);
                }
                self.stop_second();
                if let Some(live) = &mut self.live {
                    self.transport.clear_video_sink(0);
                    drop_blocking((live.video.take(), live.audio.take()));
                }
            }
            MediaSwitch::Open | MediaSwitch::OpenAudio => {
                if switch == MediaSwitch::Open {
                    self.first_video();
                }
                let audio = self.start_audio(None);
                if let Some(live) = &mut self.live {
                    live.audio = audio;
                }
            }
            MediaSwitch::Nothing => {}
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

    /// (Re)starts capture with the current config. In a session without picture it only points input
    /// at the display that would be captured.
    fn start_video(&mut self) -> anyhow::Result<()> {
        match video_start(self.no_media, self.live.is_some()) {
            VideoStart::NoMedia => {
                self.refresh_input_rect();
                return Ok(());
            }
            VideoStart::NotLive => return Ok(()),
            VideoStart::Open => {}
        }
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
        let (width, height) = scale::size(self.config.width, self.config.height, self.scale_step());
        let mut config = VideoConfig {
            codec,
            bitrate_kbps: self.start_kbps_in(codec),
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
                // The other codec's encoder can take less.
                config.bitrate_kbps = self.start_kbps_in(fallback);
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
            None,
        ));
        live.video = Some(Video {
            pipeline,
            generation: self.generation,
            config: config.clone(),
        });
        live.bitrate_kbps = config.bitrate_kbps;
        self.last_restart = Some(Instant::now());
        if let Some(input) = &live.input {
            input.set_display(0, rect(&info));
        }
        self.display = Some(info.id);
        self.set_display_origin(&info);
        tracing::info!(display = info.id.0, ?config, "streaming");
        ws_diag::diag!("streaming", "display={} config={config:?}", info.id.0);
        self.set_ceiling();
        self.sync_second();
        Ok(())
    }

    fn video_stopped(&mut self, generation: u64) {
        // One that stopped while parked, kept from the last connection or opened ahead of the next:
        // the next connection opens a new one instead of picking up a dead one.
        if let Some(parked) = self
            .parked
            .as_ref()
            .filter(|p| p.video.generation == generation)
        {
            if parked.prewarmed.is_some() {
                ws_diag::diag!("prewarm", "dropped why=stopped");
            } else {
                ws_diag::diag!("parked", "dropped why=stopped");
            }
            if let Some(parked) = self.parked.take() {
                drop_blocking(parked);
            }
            return;
        }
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

    /// Where an encoder for `codec` starts as the only stream.
    fn start_kbps_in(&self, codec: VideoCodec) -> u32 {
        let cap = codec_kbps(self.config.bitrate_kbps, codec);
        target_kbps(self.estimate_bps(), 1.0, cap, self.counted_sound())
    }

    /// The codec of the running video, or the one it will start in.
    fn video_codec(&self) -> VideoCodec {
        self.lane_video(0)
            .map(|v| v.config.codec)
            .or_else(|| self.streaming_codec())
            .unwrap_or(self.config.codec)
    }

    /// What the video leaves of the estimate for game sound, in kb/s; `None` if it is not counted
    /// (see [`sound_share`]).
    fn counted_sound(&self) -> Option<u32> {
        (self.game_sound && sound_share::leaves_room()).then(|| {
            let (kbps, frame_ms) = self.audio;
            let twice = self.audio_redundant.load(Ordering::Relaxed);
            self.sound_rate.kbps(kbps, frame_ms, twice)
        })
    }

    /// The current bandwidth estimate, or what a new connection starts from.
    fn estimate_bps(&self) -> u64 {
        let bps = self
            .last_bwe
            .unwrap_or_else(|| self.kept_estimate().unwrap_or_else(new_link_bps));
        opening_estimate(bps, self.opening)
    }

    /// What a new connection starts from if the last one ended recently.
    fn kept_estimate(&self) -> Option<u64> {
        self.previous_bwe
            .filter(|(_, at)| at.elapsed() < ws_transport::ESTIMATE_KEPT_FOR)
            .map(|(bps, _)| (bps as f64 * ws_transport::KEPT_ESTIMATE_SHARE) as u64)
    }

    /// Whether a connection coming up now starts with an estimate that is only a guess (see the
    /// module docs).
    fn opens_blind(&self) -> bool {
        !ws_capture::ttff_old() && self.kept_estimate().is_none()
    }

    /// Starts the opening of a connection, which lasts [`OPENING`] at most (see the module docs).
    fn start_opening(&mut self) {
        self.opening = self.opens_blind();
        if self.opening {
            let (tx, session) = (self.later_tx.clone(), self.session);
            tokio::spawn(async move {
                tokio::time::sleep(OPENING).await;
                let _ = tx.send(Later::Opened { session }).await;
            });
        }
    }

    /// Lets the frames after the first picture go, if they still wait.
    fn end_opening(&mut self, why: &str) {
        if !std::mem::take(&mut self.opening) {
            return;
        }
        ws_diag::diag!("opening", "over why={why} bwe={:?}", self.last_bwe);
        if let Some(video) = self.lane_video(0) {
            video.pipeline.set_held(None);
        }
    }

    /// The encoder target of each stream.
    fn split_kbps(&self) -> [u32; 2] {
        let bwe = self.estimate_bps();
        let sound = self.counted_sound();
        let codec = self.video_codec();
        let cap = codec_kbps(self.config.bitrate_kbps, codec);
        let live = self.live.as_ref();
        let pixels = |v: &Video| f64::from(v.config.width) * f64::from(v.config.height);
        let (Some(main), Some(second)) = (
            live.and_then(|l| l.video.as_ref()),
            live.and_then(|l| l.second.as_ref()),
        ) else {
            return [target_kbps(bwe, 1.0, cap, sound), 0];
        };
        let (p0, p1) = (pixels(main).max(1.0), pixels(&second.video).max(1.0));
        let share = p0 / (p0 + p1);
        let cap1 = (f64::from(self.config.bitrate_kbps) * (p1 / p0).powf(0.9)) as u32;
        [
            target_kbps(bwe, share, cap, sound),
            target_kbps(bwe, 1.0 - share, codec_kbps(cap1, codec), sound),
        ]
    }

    /// Lets the bandwidth estimate probe up to the browser's bitrate setting, or as far as the codec
    /// goes, and no further. Without picture and sound there is nothing to probe for.
    fn set_ceiling(&self) {
        let cap = codec_kbps(self.config.bitrate_kbps, self.video_codec());
        self.transport
            .set_max_bitrate(ceiling_bps(self.no_media, cap, self.second.is_some()));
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

    /// Lets both size controllers know if the picture grew from the step `before`, so that either
    /// one shrinking it again soon counts as a size that didn't hold (see [`crate::bottleneck`]).
    fn share_step_up(&mut self, before: usize) {
        if !bottleneck::steps_up_shared() {
            return;
        }
        let after = self.scale_step();
        bottleneck::share_step_up(
            Instant::now(),
            before,
            after,
            &mut self.autoscale,
            &mut self.bottleneck,
        );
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
        let before = self.scale_step();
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
            self.share_step_up(before);
            self.request_rebuild();
        }
    }

    /// Adds the last second to the summary in the ordinary log.
    fn log_stream(&mut self, s: &TransportStats, sent: &SentFrames, pipeline: PipelineStats) {
        let limit_kbps = codec_kbps(self.config.bitrate_kbps, self.video_codec());
        let Some(live) = &mut self.live else { return };
        let Some(video) = &live.video else { return };
        let decoded = self
            .client_stats
            .as_ref()
            // A page in the background shows nothing, and says so.
            .filter(|(c, at)| at.elapsed() < bottleneck::CLIENT_STATS_TTL && !c.hidden)
            .map(|(c, _)| c.fps);
        let second = stream_log::Second {
            images: pipeline.images,
            sent: sent.frames,
            held: pipeline.held,
            dropped: s.trouble.late_frames + s.trouble.lost_frames,
            decoded,
            target_kbps: live.bitrate_kbps,
            limit_kbps,
            estimate_kbps: s.bwe.map(|b| (b / 1000) as u32),
            rtt: s.rtt,
            loss: s.egress_loss,
            size: stream_log::Size(video.config.width, video.config.height),
            route: s.over_tcp.map(|tcp| {
                if tcp {
                    stream_log::Route::Tcp
                } else {
                    stream_log::Route::Udp
                }
            }),
            sound: self.game_sound.then_some(stream_log::Sound {
                set_kbps: self.audio.0,
                sent_kbps: self.sound_rate.last(),
                twice: s.redundant_audio,
            }),
        };
        if let Some(minute) = live.stream_log.second(Instant::now(), &second) {
            tracing::info!("stream, last minute: {minute}");
        }
    }

    /// Tells the browser how the host side of the stream is doing.
    fn report_stats(&mut self, s: &TransportStats, sent: SentFrames, pipeline: PipelineStats) {
        // What the encoder can use, or a setting above that would look like a slow link.
        let max_kbps = codec_kbps(self.config.bitrate_kbps, self.video_codec());
        let Some(live) = &self.live else { return };
        if live.video.is_none() || !self.control_open {
            return;
        }
        let keyframe_requests = self.keyframe_requests.swap(0, Ordering::Relaxed);
        self.reply(HostControl::VideoStats(VideoStats {
            // What it runs at, which is not what it was asked for if it refused that.
            encoder_kbps: pipeline.encoder_kbps,
            max_kbps,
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
        if bps > new_link_bps() {
            self.end_opening("fast");
        }
        self.apply_bitrate(false);
    }

    /// Restarts the pipeline at another size when the bitrate has been too low (or plenty) for the
    /// current one for a while.
    fn check_scale(&mut self, s: &TransportStats, sent: &SentFrames) {
        if !self.live.as_ref().is_some_and(|l| l.video.is_some()) {
            return;
        }
        // The rate is held down on purpose, which says nothing about the size the link can carry.
        if self.opening {
            return;
        }
        let load = scale::Load {
            kbps: self.start_kbps(),
            sent_kbps: (sent.bytes * 8 / 1000) as u32,
            dropped: s.trouble.late_frames + s.trouble.lost_frames + s.trouble.send_drops > 0,
        };
        let before = self.scale_step();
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
        self.share_step_up(before);
        self.request_rebuild();
    }

    /// Moves the encoder to the target for the latest estimate, unless the change is too small to
    /// matter.
    fn apply_bitrate(&mut self, force: bool) {
        if self.lane_video(0).is_none() {
            return;
        }
        let sound = self.counted_sound();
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
                "kbps={kbps} from={} bwe={:?} sound={sound:?}",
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
                if self.waking.is_none() && self.stalls.asked(Instant::now()) {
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
                let fps = finite(c.fps, 1000.0);
                self.stalls.reported(fps);
                self.client_stats = Some((
                    ClientStats {
                        fps,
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
        self.sound_rate.restart(Instant::now());
        self.apply_bitrate(false);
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
            Later::ParkExpire {
                session,
                generation,
            } => {
                if session == self.session && self.live.is_none() {
                    // Only the pipeline this was set for: that one may have stopped and been
                    // dropped, and another opened ahead of the next connection since.
                    if let Some(parked) = self.parked.take_if(|p| p.video.generation == generation)
                    {
                        let prewarmed = parked.prewarmed.is_some();
                        drop_blocking(parked);
                        if prewarmed {
                            ws_diag::diag!("prewarm", "dropped why=expired");
                            tracing::info!("the browser never connected; capture stopped");
                        } else {
                            tracing::info!("nobody came back; capture stopped");
                        }
                    }
                }
            }
            Later::Prewarmed(ready) => self.prewarmed(*ready),
            Later::PrewarmOverdue { session, id } => {
                if session == self.session
                    && self.prewarming == Some(id)
                    && self.live.as_ref().is_some_and(|l| l.video.is_none())
                {
                    tracing::warn!(
                        "the capture opened for this connection is taking too long; opening again"
                    );
                    self.drop_prewarm("overdue");
                    self.first_video();
                }
            }
            Later::Opened { session } => {
                if session == self.session && self.opening {
                    self.end_opening("time");
                    self.apply_bitrate(false);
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
        if config.bitrate_kbps != self.config.bitrate_kbps {
            tracing::info!(
                from_kbps = self.config.bitrate_kbps,
                to_kbps = config.bitrate_kbps,
                "the browser changed the bitrate limit"
            );
        }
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
            None,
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
        let encoders = if self.asks_encoders(browser.is_some()) {
            // Usually the cached result, but it probes (~170 ms: a D3D11 device and an encoder
            // session per GPU) after a failed open dropped that, or while the probe at host start
            // is still running, so it stays off the runtime's worker.
            block_in_place(ws_capture::encoders)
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

    /// Whether a codec choice, left to the host if `auto`, needs to know what this PC encodes, which
    /// can mean waiting for the probe. Without a picture nothing is encoded.
    fn asks_encoders(&self, auto: bool) -> bool {
        auto && !self.no_media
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
        if self.asks_encoders(auto) {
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

/// Why a new signaling session does not open video ahead of its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrewarmSkip {
    /// `WS_G50_TTFF=old`.
    Old,
    /// Video is already live, parked or opening.
    Running,
    /// The signaling session ended before this loop heard of it.
    Ended,
    /// The browser wants no picture and no sound.
    NoMedia,
    /// The monitors are off, dimmed or in an unknown state: they are woken on connect, and video
    /// waits for them then (see [`Media::prewarm`]).
    DisplaysOff,
}

impl PrewarmSkip {
    fn name(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::Running => "running",
            Self::Ended => "ended",
            Self::NoMedia => "no_media",
            Self::DisplaysOff => "displays_off",
        }
    }
}

/// See [`PrewarmSkip`]; `None` to open video ahead of the connection. `running`: video is live,
/// parked or opening; `session_live`: the signaling session is still current; `no_media`: it is one
/// without picture and sound; `displays`: the console display state.
fn prewarm_skip(
    old: bool,
    running: bool,
    session_live: bool,
    no_media: bool,
    displays: Option<wake::DisplayState>,
) -> Option<PrewarmSkip> {
    if old {
        Some(PrewarmSkip::Old)
    } else if running {
        Some(PrewarmSkip::Running)
    } else if !session_live {
        Some(PrewarmSkip::Ended)
    } else if no_media {
        Some(PrewarmSkip::NoMedia)
    } else if wake::should_nudge(displays) {
        Some(PrewarmSkip::DisplaysOff)
    } else {
        None
    }
}

/// What [`Media::start_video`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoStart {
    /// The session is one without picture: nothing is captured.
    NoMedia,
    /// No connection is up.
    NotLive,
    Open,
}

fn video_start(no_media: bool, live: bool) -> VideoStart {
    if no_media {
        VideoStart::NoMedia
    } else if live {
        VideoStart::Open
    } else {
        VideoStart::NotLive
    }
}

/// What [`Media::start_audio`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioStart {
    /// The session is one without sound: a parked capture is closed too.
    NoMedia,
    /// The parked capture goes on.
    Reuse,
    Open,
    /// Game audio is off on this host.
    Off,
}

/// See [`AudioStart`]; `parked`: a capture kept from the last connection is there.
fn audio_start(no_media: bool, parked: bool, game_audio: bool) -> AudioStart {
    if no_media {
        AudioStart::NoMedia
    } else if parked {
        AudioStart::Reuse
    } else if game_audio {
        AudioStart::Open
    } else {
        AudioStart::Off
    }
}

/// What [`Media::switch_media`] does with the media there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaSwitch {
    /// Close it all: what runs, what opens and what is parked.
    Drop,
    /// Open picture and sound.
    Open,
    /// Only the sound: the monitors are being woken, and the picture starts once they are on
    /// ([`Media::wake_tick`]).
    OpenAudio,
    /// Nobody is connected, so the next connection opens what it needs.
    Nothing,
}

/// See [`MediaSwitch`]: `no_media` is what the session is switched to, `live` whether a connection
/// is up, `waking` whether its monitors are being woken.
fn media_switch(no_media: bool, live: bool, waking: bool) -> MediaSwitch {
    if no_media {
        MediaSwitch::Drop
    } else if !live {
        MediaSwitch::Nothing
    } else if waking {
        MediaSwitch::OpenAudio
    } else {
        MediaSwitch::Open
    }
}

/// Where a pipeline opened ahead of the connection goes when it is ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrewarmPlace {
    /// The connection came up while it opened and is waiting for it.
    Live,
    /// Nobody is connected yet: it waits as a parked pipeline.
    Parked,
    /// Video started some other way meanwhile: it is closed.
    Unused,
}

/// See [`PrewarmPlace`]: `live` is whether a connection is up and whether it has video, `parked`
/// whether a pipeline is parked.
fn prewarm_place(live: Option<bool>, parked: bool) -> PrewarmPlace {
    match live {
        Some(false) => PrewarmPlace::Live,
        None if !parked => PrewarmPlace::Parked,
        _ => PrewarmPlace::Unused,
    }
}

/// Whether a pipeline opened ahead of the connection with `opened` streams what the connection
/// wants: `wanted` (see [`Media::wanted_video`]) apart from the bitrate, which changes without a
/// new pipeline. `None` (no codec the browser accepted) never fits.
fn prewarm_fits(opened: &VideoConfig, wanted: Option<&VideoConfig>) -> bool {
    wanted.is_some_and(|w| {
        *opened
            == VideoConfig {
                bitrate_kbps: opened.bitrate_kbps,
                ..w.clone()
            }
    })
}

/// Holds back a pipeline opened ahead of the connection (see the module docs) until it is in use,
/// and then until its next keyframe, so the transport sees neither frames written before the
/// connection (skipped) nor frames the browser can't decode yet (dropped as broken, and counted as
/// lost). Old-arm and ordinary pipelines have none.
#[derive(Debug, Clone, Default)]
struct Gate(Arc<AtomicU64>);

impl Gate {
    /// Opens at `now` ([`ws_proto::mono_now`]; 0 is shut).
    fn open(&self, now: u64) {
        self.0.store(now.max(1), Ordering::Relaxed);
    }

    /// Whether a frame whose encode started at `encode_start` may pass, given whether the frames
    /// before it were `held`. A keyframe already in the encoder when the gate opened may not: the
    /// one asked for on opening follows it, and a slow link should not get both.
    fn passes(&self, held: &mut bool, keyframe: bool, encode_start: u64) -> bool {
        let opened = self.0.load(Ordering::Relaxed);
        if *held && opened != 0 && keyframe && encode_start >= opened {
            *held = false;
        }
        !*held
    }
}

/// Takes frames from a capture pipeline to the transport as video stream `lane`, once `gate` (if
/// any) lets them through.
async fn forward_video(
    mut frames: mpsc::Receiver<EncodedFrame>,
    transport: Transport,
    sent: Option<Arc<Mutex<SentFrames>>>,
    stopped: mpsc::Sender<u64>,
    generation: u64,
    lane: u8,
    gate: Option<Gate>,
) {
    let mut held = gate.is_some();
    let mut held_frames = 0u32;
    while let Some(mut frame) = frames.recv().await {
        if let Some(gate) = &gate {
            let was_held = held;
            if !gate.passes(&mut held, frame.keyframe, frame.encode_start_time) {
                held_frames += 1;
                continue;
            }
            if was_held {
                ws_diag::diag!(
                    "prewarm",
                    "first_frame idx={} held={held_frames}",
                    frame.frame_index
                );
            }
        }
        ws_diag::diag!(
            "handoff",
            "lane={lane} idx={} since_enc_ms={:.2}",
            frame.frame_index,
            ws_proto::mono_now().saturating_sub(frame.encode_done_time) as f64 / 1000.0
        );
        if let Some(sent) = &sent {
            let mut sent = sent.lock().ignore_poison();
            sent.add(&frame);
        }
        frame.lane = lane;
        transport.send_video(frame);
    }
    tokio::time::sleep(VIDEO_RESTART_DELAY).await;
    let _ = stopped.send(generation).await;
}

/// Takes game audio to the transport, counting its bytes in `sent`.
async fn forward_audio(
    mut packets: mpsc::Receiver<ws_proto::AudioPacket>,
    transport: Transport,
    sent: Arc<AtomicU64>,
) {
    while let Some(packet) = packets.recv().await {
        sent.fetch_add(packet.data.len() as u64, Ordering::Relaxed);
        transport.send_audio(packet);
    }
}

/// Runs `open`, a pipeline open off the event loop, with a panic in it turned into an error, so
/// whoever waits for its result gets one ([`PREWARM_WAIT`] bounds an open that never returns).
/// The panic hook has logged the panic itself by then.
fn open_caught<T>(open: impl FnOnce() -> ws_capture::Result<T>) -> ws_capture::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(open)).unwrap_or_else(|_| {
        Err(ws_capture::CaptureError::Platform(
            "opening the capture crashed".into(),
        ))
    })
}

/// The browser's keyframe requests for stalled video, and the restarts they led to.
///
/// A restart is for one stall that keyframes don't end. On a lossy link with a long round trip the
/// browser asks about many short breaks, each of which its keyframe repairs, and restarting healthy
/// video for them only adds another gap. So asks count together only until the browser reports
/// decoded frames.
#[derive(Debug, Default)]
struct Stalls {
    /// When the browser asked, in the stall that is still going on.
    asks: Vec<Instant>,
    /// When video was last restarted for a stall, to back off.
    restarts: Vec<Instant>,
}

impl Stalls {
    /// Records a browser keyframe request; true once it has asked [`STALL_ASKS`] times within
    /// [`STALL_WINDOW`] with no restart and no decoded frame between.
    fn asked(&mut self, now: Instant) -> bool {
        self.asks.retain(|t| now.duration_since(*t) < STALL_WINDOW);
        self.asks.push(now);
        if self.asks.len() < STALL_ASKS {
            return false;
        }
        self.asks.clear();
        self.restarts
            .retain(|t| now.duration_since(*t) < STALL_BACKOFF);
        if self.restarts.len() >= STALL_RESTARTS {
            tracing::warn!(
                "the browser's video is still stalled after restarts; not restarting again for now"
            );
            return false;
        }
        self.restarts.push(now);
        true
    }

    /// Takes the browser's once-a-second report of `fps` frames decoded a second: any at all end
    /// the stall. The browser asks at least a second after its last decoded frame, so a report
    /// falls between the asks of two separate stalls. Both are about the main monitor's video, also
    /// while a second one streams.
    fn reported(&mut self, fps: f32) {
        if fps > 0.0 {
            self.asks.clear();
        }
    }

    /// The connection ended: its asks say nothing about the next one's video. The restarts still
    /// count, or a browser that reconnects would escape the backoff.
    fn stopped(&mut self) {
        self.asks.clear();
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

/// What the transport's estimate starts from without a kept one; `WS_G50_START_KBPS` replaces it on
/// both sides ([`ws_transport::start_bps`]).
fn new_link_bps() -> u64 {
    ws_transport::start_bps(TransportConfig::default().initial_bitrate_bps)
}

/// The estimate to encode for: no more than [`OPENING_BPS`] while the connection is `opening`.
fn opening_estimate(bps: u64, opening: bool) -> u64 {
    if opening { bps.min(OPENING_BPS) } else { bps }
}

/// The configured rate `kbps`, or the most `codec`'s encoder takes if that is less: the one limit
/// for the encoder's target and for how far the estimate probes.
fn codec_kbps(kbps: u32, codec: VideoCodec) -> u32 {
    kbps.min(caps::max_kbps(codec))
}

/// Encoder bitrate of a stream that gets `share` of the video's part of a bandwidth estimate, capped
/// by `max_kbps`; `sound` is what game sound takes of the estimate, `None` if that isn't counted.
fn target_kbps(bwe_bps: u64, share: f64, max_kbps: u32, sound: Option<u32>) -> u32 {
    let kbps = (sound_share::video_bps(bwe_bps, sound) * share / 1000.0) as u64;
    let least = if sound.is_some() {
        MIN_KBPS_WITH_SOUND
    } else {
        MIN_KBPS
    };
    (kbps.min(u64::from(max_kbps)) as u32).max(least)
}

/// How far the bandwidth estimate may probe for a video bitrate of at most `cap_kbps`, or without
/// picture and sound.
fn ceiling_bps(no_media: bool, cap_kbps: u32, two_streams: bool) -> u64 {
    if no_media {
        return NO_MEDIA_BPS;
    }
    let streams = if two_streams { 2.0 } else { 1.0 };
    sound_share::estimate_for(f64::from(cap_kbps) * streams) + NON_VIDEO_BPS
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
    fn only_asks_with_no_decoded_frame_between_restart_the_video() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);

        // One stall: the third ask restarts the video.
        let mut s = Stalls::default();
        for (ms, restart) in [(0, false), (2000, false), (4000, true)] {
            s.reported(0.0);
            assert_eq!(s.asked(at(ms)), restart, "{ms}");
        }

        // 3% loss and 200 ms of round trip: a break every 2.7 s, each ended by its keyframe.
        let mut s = Stalls::default();
        for i in 0..100 {
            assert!(!s.asked(at(i * 2700)), "ask {i}");
            s.reported(20.0);
        }

        // A still desktop decodes just under one frame a second.
        s.asked(at(300_000));
        s.asked(at(302_000));
        s.reported(0.98);
        assert!(!s.asked(at(304_000)));
    }

    #[test]
    fn a_new_connection_starts_without_the_last_ones_asks_but_keeps_its_restarts() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut s = Stalls::default();
        s.asked(at(0));
        s.asked(at(1));
        s.stopped();
        assert!(!s.asked(at(2)));
        assert!(!s.asked(at(3)));
        assert!(s.asked(at(4)));

        // Two more restarts use up the backoff window, whatever the connection.
        for (secs, restart) in [(5, true), (8, true), (11, false)] {
            s.stopped();
            assert!(!s.asked(at(secs)));
            assert!(!s.asked(at(secs + 1)));
            assert_eq!(s.asked(at(secs + 2)), restart, "{secs}");
        }
    }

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
    fn a_session_without_media_opens_none_whatever_else_holds() {
        for a in [false, true] {
            assert_eq!(video_start(true, a), VideoStart::NoMedia);
            for b in [false, true] {
                assert_eq!(audio_start(true, a, b), AudioStart::NoMedia);
                assert_eq!(media_switch(true, a, b), MediaSwitch::Drop);
            }
            for cap in [0, 500, 30_000, 200_000] {
                assert_eq!(ceiling_bps(true, cap, a), 100_000);
            }
        }
    }

    #[test]
    fn an_ordinary_session_opens_picture_and_sound() {
        assert_eq!(video_start(false, true), VideoStart::Open);
        assert_eq!(video_start(false, false), VideoStart::NotLive);
        // Sound kept from the last connection goes on, also when none would be opened now.
        assert_eq!(audio_start(false, true, true), AudioStart::Reuse);
        assert_eq!(audio_start(false, true, false), AudioStart::Reuse);
        assert_eq!(audio_start(false, false, true), AudioStart::Open);
        assert_eq!(audio_start(false, false, false), AudioStart::Off);
        // Coming from a session without them, with its connection still up or not.
        assert_eq!(media_switch(false, true, false), MediaSwitch::Open);
        assert_eq!(media_switch(false, true, true), MediaSwitch::OpenAudio);
        for waking in [false, true] {
            assert_eq!(media_switch(false, false, waking), MediaSwitch::Nothing);
        }
    }

    /// A [`Media`] on no network, whose sessions can't open anything on the machine the test runs on
    /// even if they try: the browser took none of the codecs, and there is no such sound device.
    /// Each try leaves a trace, an error for the browser or what [`Bench::sound_tried`] sees.
    struct Bench {
        media: Media,
        queues: Queues,
        peers: watch::Sender<Peer>,
        remote: ws_transport::Remote,
        _codecs: watch::Sender<Option<Vec<VideoCodec>>>,
    }

    impl Bench {
        fn new() -> Self {
            Self::with_codecs(Some(Vec::new()))
        }

        fn with_codecs(accepted: Option<Vec<VideoCodec>>) -> Self {
            let (transport, _, remote) = Transport::remote();
            let mut opts = crate::options::ServeOptions::parse(&["--no-clipboard".into()])
                .unwrap()
                .media;
            opts.game_audio = true;
            opts.audio_device = Some("no such device (web-stream test)".into());
            let (codecs_tx, codecs) = watch::channel(accepted);
            let (peers_tx, peers) = watch::channel(Peer::default());
            let (events, _) = mpsc::unbounded_channel();
            let (media, queues) = Media::new(transport, opts, codecs, peers, events);
            Self {
                media,
                queues,
                peers: peers_tx,
                remote,
                _codecs: codecs_tx,
            }
        }

        /// A connection is up. Made here, as [`Media::start`] would wake the monitors.
        fn connect(&mut self) {
            let media = &mut self.media;
            media.live = Some(Live {
                input: None,
                _cursor: CursorSession::start(
                    media.transport.clone(),
                    media.cursor_target.subscribe(),
                ),
                video: None,
                second: None,
                audio: None,
                audio_health: AudioHealth::new(Instant::now()),
                stream_log: StreamLog::new(Instant::now()),
                mic: None,
                bitrate_kbps: 1000,
            });
        }

        /// Starts sound as a connection does.
        fn start_sound(&mut self) {
            let audio = self.media.start_audio(None);
            self.media.live.as_mut().unwrap().audio = audio;
        }

        /// It failed, for want of the device; or it runs, where another test of this process has
        /// turned the synthetic one on.
        fn sound_tried(&self) -> bool {
            let runs = self.media.live.as_ref().is_some_and(|l| l.audio.is_some());
            runs || !self.media.game_sound
        }

        /// Signaling sets up a peer connection.
        fn signal(&mut self, no_media: bool) {
            self.peers.send_modify(|p| {
                p.count += 1;
                p.live = true;
                p.no_media = no_media;
            });
            self.media.sync_peer();
        }

        /// What the transport was asked for since the last call.
        async fn asked(&mut self) -> Vec<String> {
            let mut asked = Vec::new();
            while let Ok(Some(cmd)) =
                tokio::time::timeout(Duration::from_millis(50), self.remote.next()).await
            {
                asked.push(format!("{cmd:?}"));
            }
            asked
        }

        /// Whether the browser was told of an error since the last call.
        fn errors(&mut self) -> usize {
            std::iter::from_fn(|| self.queues.control.try_recv().ok())
                .filter(|m| matches!(m, HostControl::Error { .. }))
                .count()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_media_tries_neither_picture_nor_sound() {
        let mut b = Bench::new();
        b.connect();
        b.media.no_media = true;
        assert!(b.media.start_video().is_ok());
        b.start_sound();
        assert!(!b.sound_tried());
        // The third restarts video that stalls.
        for _ in 0..3 {
            b.media.control(br#"{"type":"requestKeyframe"}"#);
        }
        assert_eq!(b.errors(), 0);
        assert_eq!(b.asked().await, [""; 0]);

        // The same in an ordinary session is tried, or the above would say nothing.
        b.media.no_media = false;
        assert!(b.media.start_video().is_err());
        b.start_sound();
        assert!(b.sound_tried());
        for _ in 0..3 {
            b.media.control(br#"{"type":"requestKeyframe"}"#);
        }
        assert_eq!(b.errors(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_wants_no_media_ends_it_and_the_next_one_gets_it_back() {
        let mut b = Bench::new();
        b.connect();
        b.media.previous_bwe = Some((9_000_000, Instant::now()));
        b.media.last_bwe = Some(9_000_000);
        b.media.live_device = Some(String::new());
        b.media.prewarming = Some(1);
        b.signal(true);
        assert!(b.media.no_media);
        assert_eq!(b.media.prewarming, None);
        assert_eq!((b.media.previous_bwe, b.media.last_bwe), (None, None));
        // Else an estimate that still comes on the old connection would be kept when it ends.
        assert_eq!(b.media.live_device, None);
        assert_eq!(
            b.asked().await,
            ["MaxBitrate(100000)", "VideoSink(0, false)"]
        );
        // A restart keeps the session as it is.
        b.signal(true);
        assert_eq!(b.asked().await, [""; 0]);

        b.media.live = None;
        b.media.last_bwe = Some(90_000);
        b.signal(false);
        assert!(!b.media.no_media);
        assert_eq!(b.media.last_bwe, None);
        let asked = b.asked().await;
        let usual = ceiling_bps(
            false,
            codec_kbps(b.media.config.bitrate_kbps, b.media.video_codec()),
            false,
        );
        assert_eq!(asked, [format!("MaxBitrate({usual})")]);
        assert_eq!(b.errors(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switch_back_to_media_opens_picture_and_sound_unless_the_monitors_wake() {
        for (switch, video) in [(MediaSwitch::Open, 1), (MediaSwitch::OpenAudio, 0)] {
            let mut b = Bench::new();
            b.connect();
            b.media.apply_switch(switch);
            assert_eq!(b.errors(), video, "{switch:?}");
            assert!(b.sound_tried(), "{switch:?}");
            assert!(b.media.opened_early, "{switch:?}");
            b.media.apply_switch(MediaSwitch::Drop);
            assert!(!b.media.opened_early);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_media_opens_nothing_ahead_and_asks_no_encoder() {
        let mut b = Bench::new();
        let on = Some(wake::DisplayState::On);
        assert_eq!(b.media.why_no_prewarm(true, on), None);
        assert!(b.media.asks_encoders(true));
        b.media.no_media = true;
        assert_eq!(b.media.why_no_prewarm(true, on), Some(PrewarmSkip::NoMedia));
        assert!(!b.media.asks_encoders(true));
    }

    /// Real pipelines, on fake displays. On Windows there is no fake sound device, so there this says
    /// nothing about sound.
    #[cfg(feature = "synthetic")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_media_closes_what_runs_and_what_is_parked() {
        ws_capture::synthetic::enable(2);
        #[cfg(not(windows))]
        crate::use_synthetic_audio();
        for parked in [false, true] {
            let mut b = Bench::with_codecs(None);
            b.media.config.codec = VideoCodec::H264;
            b.media.second = Some(DisplayId(1));
            b.connect();
            b.media.start_video().unwrap();
            b.start_sound();
            let live = b.media.live.as_ref().unwrap();
            assert!(live.video.is_some() && live.second.is_some());
            assert_eq!(live.audio.is_some(), cfg!(not(windows)));
            if parked {
                b.media.stop();
                assert!(b.media.parked.is_some());
            }

            b.signal(true);
            assert!(b.media.parked.is_none());
            assert_eq!(b.media.live.is_none(), parked);
            if let Some(live) = &b.media.live {
                assert!(live.video.is_none(), "video runs on");
                assert!(live.second.is_none(), "the second monitor's video runs on");
                assert!(live.audio.is_none(), "sound runs on");
            }
        }
    }

    /// Mouse positions are relative to the display the browser would see.
    #[cfg(feature = "synthetic")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_media_still_points_input_at_the_chosen_display() {
        ws_capture::synthetic::enable(2);
        let second = ws_capture::list_displays().unwrap()[1].clone();
        assert_ne!((second.x, second.y), (0, 0));
        let mut b = Bench::new();
        b.connect();
        b.media.no_media = true;
        b.media.display = Some(second.id);
        b.media.start_video().unwrap();
        assert_eq!(b.media.display_origin, (second.x, second.y));
    }

    #[test]
    fn video_opens_ahead_of_the_connection_only_in_the_new_arm() {
        use wake::DisplayState::{Dimmed, Off, On};
        assert_eq!(prewarm_skip(false, false, true, false, Some(On)), None);
        // Already live, parked or opening.
        assert_eq!(
            prewarm_skip(false, true, true, false, Some(On)),
            Some(PrewarmSkip::Running)
        );
        // WS_G50_TTFF=old waits for the connection, as before.
        assert_eq!(
            prewarm_skip(true, false, true, false, Some(On)),
            Some(PrewarmSkip::Old)
        );
        assert_eq!(
            prewarm_skip(true, true, false, false, None),
            Some(PrewarmSkip::Old)
        );
        // The session ended before its connection came up.
        assert_eq!(
            prewarm_skip(false, false, false, false, Some(On)),
            Some(PrewarmSkip::Ended)
        );
        // No picture was asked for, whatever else holds.
        for old in [false, true] {
            for running in [false, true] {
                for live in [false, true] {
                    for state in [Some(On), Some(Off), None] {
                        assert!(prewarm_skip(old, running, live, true, state).is_some());
                    }
                }
            }
        }
        assert_eq!(
            prewarm_skip(false, false, true, true, Some(On)),
            Some(PrewarmSkip::NoMedia)
        );
        // Monitors that may be asleep are woken on connect, and video waits for them then.
        for state in [Some(Off), Some(Dimmed), None] {
            assert_eq!(
                prewarm_skip(false, false, true, false, state),
                Some(PrewarmSkip::DisplaysOff),
                "{state:?}"
            );
        }
    }

    #[test]
    fn an_open_that_panics_reports_a_failure() {
        // Otherwise `Later::Prewarmed` never comes and `Media::prewarming` stays set, so every
        // later connection would wait for it.
        let panicked = open_caught::<u32>(|| panic!("driver fault"));
        let crashed = |r: &ws_capture::Result<u32>| matches!(r, Err(ws_capture::CaptureError::Platform(m)) if m.contains("crashed"));
        assert!(crashed(&panicked), "{panicked:?}");
        assert_eq!(open_caught(|| Ok(7)).ok(), Some(7));
        assert!(matches!(
            open_caught::<u32>(|| Err(ws_capture::CaptureError::Stopped)),
            Err(ws_capture::CaptureError::Stopped)
        ));
    }

    #[test]
    fn a_prewarmed_pipeline_in_a_codec_the_answer_turned_down_is_replaced() {
        let opened = VideoConfig {
            codec: VideoCodec::H265,
            bitrate_kbps: 8_000,
            ..VideoConfig::default()
        };
        // Opened before the answer: the configured H.265, as nothing ruled it out yet.
        assert_eq!(
            codec::pick_codec(VideoCodec::H265, None, &[]),
            Some(VideoCodec::H265)
        );
        // The answer only takes H.264, so the connection wants H.264.
        let answer = [VideoCodec::H264];
        let codec = codec::pick_codec(VideoCodec::H265, Some(&answer), &[]).unwrap();
        let wanted = VideoConfig {
            codec,
            ..opened.clone()
        };
        assert!(!prewarm_fits(&opened, Some(&wanted)));
        // No codec at all never fits: the usual open reports it to the browser.
        assert!(!prewarm_fits(&opened, None));
        // The same stream fits, whatever bitrate it was opened at.
        let same = VideoConfig {
            bitrate_kbps: 2_000,
            ..opened.clone()
        };
        assert!(prewarm_fits(&opened, Some(&same)));
        // Any other difference (a size from another scale step) does not.
        let smaller = VideoConfig {
            width: opened.width / 2,
            ..opened.clone()
        };
        assert!(!prewarm_fits(&opened, Some(&smaller)));
    }

    #[test]
    fn an_opened_pipeline_goes_to_whoever_needs_it() {
        assert_eq!(prewarm_place(Some(false), false), PrewarmPlace::Live);
        assert_eq!(prewarm_place(Some(false), true), PrewarmPlace::Live);
        assert_eq!(prewarm_place(None, false), PrewarmPlace::Parked);
        assert_eq!(prewarm_place(None, true), PrewarmPlace::Unused);
        assert_eq!(prewarm_place(Some(true), false), PrewarmPlace::Unused);
    }

    #[test]
    fn a_prewarmed_pipeline_passes_from_its_first_keyframe_once_in_use() {
        let gate = Gate::default();
        let mut held = true;
        // Before the connection, even a keyframe is held back.
        assert!(!gate.passes(&mut held, true, 100));
        assert!(!gate.passes(&mut held, false, 100));
        gate.open(100);
        // In use, but the browser can't decode from a P-frame.
        assert!(!gate.passes(&mut held, false, 100));
        // One that was in the encoder already: the keyframe asked for on opening comes next.
        assert!(!gate.passes(&mut held, true, 99));
        assert!(gate.passes(&mut held, true, 100));
        assert!(gate.passes(&mut held, false, 100));
        // A clone is the same gate (the parked pipeline and its forwarding task share it).
        let shared = Gate::default();
        let mut held = true;
        shared.clone().open(100);
        assert!(shared.passes(&mut held, true, 100));
    }

    #[test]
    fn parked_video_pauses_unless_the_switch_says_old() {
        for value in [None, Some(""), Some("new"), Some("0")] {
            assert!(pause_from_switch(value), "{value:?}");
        }
        for value in ["old", " OLD "] {
            assert!(!pause_from_switch(Some(value)), "{value:?}");
        }
    }

    #[test]
    fn bitrate_follows_estimate_under_cap() {
        assert_eq!(target_kbps(10_000_000, 1.0, 20_000, None), 7_500);
        assert_eq!(target_kbps(100_000_000, 1.0, 20_000, None), 20_000);
        assert_eq!(target_kbps(100_000, 1.0, 20_000, None), MIN_KBPS);
    }

    #[test]
    fn a_weak_link_carries_the_sound_and_the_video() {
        let target = |bwe, sound| target_kbps(bwe, 1.0, 20_000, Some(sound));
        assert_eq!(target(10_000_000, 510), 7_500);
        assert_eq!(target(1_300_000, 510), 725);
        // Silent sound takes nothing, and the floor is still the lower one.
        assert_eq!(target(1_300_000, 0), 975);
        assert_eq!(target(500_000, 0), 375);
        assert_eq!(target(1_300_000, 1020), MIN_KBPS_WITH_SOUND);
        assert_eq!(target(0, 510), MIN_KBPS_WITH_SOUND);
        // Two streams make room for it once, between them.
        let half = target_kbps(2_000_000, 0.5, 20_000, Some(510));
        assert_eq!(half, 695);
    }

    #[test]
    fn target_and_probes_stop_at_what_the_codec_takes() {
        use VideoCodec::*;
        for (codec, set, used) in [
            (H265, 86_790, 40_000),
            (Av1, 86_790, 40_000),
            (H264, 86_790, 86_790),
            (H265, 20_000, 20_000),
        ] {
            let cap = codec_kbps(set, codec);
            assert_eq!(cap, used, "{codec:?}");
            assert_eq!(target_kbps(1_000_000_000, 1.0, cap, Some(510)), used);
            // The estimate can go as far as the target needs, and not much further.
            let ceiling = ceiling_bps(false, cap, false);
            let reach = target_kbps(ceiling, 1.0, u32::MAX, None);
            assert!((used..used + 400).contains(&reach), "{codec:?}: {reach}");
            assert_eq!(target_kbps(ceiling, 1.0, cap, Some(510)), used);
        }
        assert_eq!(ceiling_bps(false, 30_000, true), 80_500_000);
    }

    #[test]
    fn an_opening_connection_is_encoded_for_a_slow_link() {
        let start = TransportConfig::default().initial_bitrate_bps;
        assert_eq!(
            target_kbps(opening_estimate(start, true), 1.0, 20_000, None),
            1_500
        );
        assert_eq!(
            target_kbps(opening_estimate(start, false), 1.0, 20_000, None),
            7_500
        );
        // Feedback that already says less is followed.
        assert_eq!(opening_estimate(1_000_000, true), 1_000_000);
    }

    #[test]
    fn bitrate_follows_down_sooner_than_up() {
        assert!(!worth_changing(10_000, 10_500));
        assert!(worth_changing(10_000, 11_000));
        assert!(!worth_changing(10_000, 9_900));
        assert!(worth_changing(10_000, 9_800));
    }
}
