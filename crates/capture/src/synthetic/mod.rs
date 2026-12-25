//! A stand-in for display capture, for tests on machines without a desktop
//! or GPU (CI, cloud sandboxes): fake displays whose frames are drawn in
//! memory and encoded in software with OpenH264.
//!
//! Each frame carries a stamp ([`stamp`]) with its capture time, display and
//! frame index, so a test reading the decoded picture in the browser can
//! measure latency, see dropped frames and tell which display it shows.
//! Pacing, backpressure and bitrate changes go through the same code as the
//! Windows pipeline (`crate::pacing`); what differs is only where the image
//! comes from and which encoder turns it into H.264.
//!
//! Off until [`enable`] is called (the test host's `--synthetic`); then every
//! function of this crate uses it instead of the platform's capture.

pub mod stamp;

use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::YUVSlices;
use tokio::sync::mpsc::{self, error::TrySendError};
use ws_diag::diag;
use ws_proto::lock::IgnorePoison;
use ws_proto::{
    DisplayId, DisplayInfo, EncodedFrame, SendBacklog, VideoCodec, VideoConfig, mono_micros,
    mono_now,
};

use crate::pacing::{Backpressure, BitrateGate, EncodeJob, Scheduler};
use crate::{CaptureError, ModeChange, Result, Tally};

use stamp::Stamp;

/// The fake displays' sizes and positions, in the order they are offered.
const LAYOUT: [(&str, i32, i32, u32, u32); 4] = [
    ("Synthetic 1", 0, 0, 1920, 1080),
    ("Synthetic 2", 1920, 0, 1280, 720),
    ("Synthetic 3", -2560, 0, 2560, 1440),
    ("Synthetic 4", 0, 1080, 1024, 768),
];
/// They all "refresh" at 60 Hz: a new image every 1/60 s.
const REFRESH_MHZ: u32 = 60_000;
/// While a due frame is held back for the send queue, how often the queue
/// is looked at again (as in the Windows pipeline).
const HOLD_POLL: Duration = Duration::from_millis(2);

struct Displays {
    current: Vec<DisplayInfo>,
    /// Each display's size before [`set_display_mode`] changed it.
    saved: Vec<(u32, u32)>,
}

impl Displays {
    /// The first `count` (1 to 4) of [`LAYOUT`]; the first is primary.
    fn new(count: usize) -> Self {
        let current: Vec<DisplayInfo> = LAYOUT
            .iter()
            .take(count.clamp(1, LAYOUT.len()))
            .enumerate()
            .map(|(i, &(name, x, y, width, height))| DisplayInfo {
                id: DisplayId(i as u32),
                name: name.into(),
                x,
                y,
                width,
                height,
                refresh_mhz: REFRESH_MHZ,
                primary: i == 0,
            })
            .collect();
        let saved = current.iter().map(|d| (d.width, d.height)).collect();
        Self { current, saved }
    }

    fn position(&self, id: DisplayId) -> Result<usize> {
        self.current
            .iter()
            .position(|d| d.id == id)
            .ok_or(CaptureError::DisplayNotFound(id))
    }

    /// Any even size from 640x360 up to the display's own is a "mode".
    fn set_mode(&mut self, id: DisplayId, width: u32, height: u32) -> Result<ModeChange> {
        let i = self.position(id)?;
        let (max_w, max_h) = self.saved[i];
        let width = width.clamp(640, max_w) & !1;
        let height = height.clamp(360, max_h) & !1;
        let info = &mut self.current[i];
        let changed = (info.width, info.height) != (width, height);
        info.width = width;
        info.height = height;
        Ok(ModeChange {
            width,
            height,
            changed,
        })
    }

    fn restore_mode(&mut self, id: DisplayId) -> Result<()> {
        let i = self.position(id)?;
        let (w, h) = self.saved[i];
        self.current[i].width = w;
        self.current[i].height = h;
        Ok(())
    }
}

static DISPLAYS: OnceLock<Mutex<Displays>> = OnceLock::new();

/// Turns the synthetic source on for the rest of the process, with
/// `displays` fake displays (1 to 4; the first is primary).
pub fn enable(displays: usize) {
    let _ = DISPLAYS.set(Mutex::new(Displays::new(displays)));
    tracing::info!(displays, "synthetic capture on");
}

/// Whether [`enable`] was called.
pub fn enabled() -> bool {
    DISPLAYS.get().is_some()
}

fn displays() -> std::sync::MutexGuard<'static, Displays> {
    DISPLAYS
        .get()
        .expect("synthetic capture not enabled")
        .lock()
        .ignore_poison()
}

pub(crate) fn list_displays() -> Result<Vec<DisplayInfo>> {
    Ok(displays().current.clone())
}

/// Fails unless there is a display `id`.
fn find(id: DisplayId) -> Result<()> {
    displays().position(id).map(|_| ())
}

pub(crate) fn set_display_mode(id: DisplayId, width: u32, height: u32) -> Result<ModeChange> {
    displays().set_mode(id, width, height)
}

pub(crate) fn restore_display_mode(id: DisplayId) -> Result<()> {
    displays().restore_mode(id)
}

enum Command {
    Select(DisplayId, std_mpsc::Sender<Result<()>>),
    Resize(u32, u32, std_mpsc::Sender<Result<()>>),
    Keyframe,
    Recover(u64),
    Bitrate(u32),
    Pause(bool),
    /// Encode only keyframes for at most this long, or everything again.
    Hold(Option<Duration>),
}

pub(crate) struct PipelineHandle {
    /// The only strong reference: dropping it tells the thread to exit.
    commands: Option<Arc<std_mpsc::Sender<Command>>>,
    thread: Option<JoinHandle<()>>,
}

impl PipelineHandle {
    pub(crate) fn start(
        display: DisplayId,
        config: VideoConfig,
        frames: mpsc::Sender<EncodedFrame>,
        backlog: SendBacklog,
        tally: Tally,
    ) -> Result<Self> {
        if config.codec != VideoCodec::H264 {
            return Err(CaptureError::NoEncoder(format!(
                "the synthetic source encodes H.264 only, not {:?}",
                config.codec
            )));
        }
        find(display)?;
        let _ = mono_now();
        let (cmd_tx, cmd_rx) = std_mpsc::channel();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("ws-capture-synthetic".into())
            .spawn(move || {
                let mut session = match Session::open(display, config, frames, backlog, tally) {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(()));
                        s
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = session.run(&cmd_rx) {
                    tracing::error!("synthetic capture stopped: {e}");
                }
            })
            .map_err(|e| CaptureError::Platform(format!("spawn capture thread: {e}")))?;
        let handle = Self {
            commands: Some(Arc::new(cmd_tx)),
            thread: Some(thread),
        };
        ready_rx.recv().map_err(|_| CaptureError::Stopped)??;
        Ok(handle)
    }

    fn send(&self, cmd: Command) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(cmd);
        }
    }

    pub(crate) fn select_display(&self, display: DisplayId) -> Result<()> {
        let (tx, rx) = std_mpsc::channel();
        self.send(Command::Select(display, tx));
        rx.recv().map_err(|_| CaptureError::Stopped)?
    }

    pub(crate) fn resize(&self, width: u32, height: u32) -> Result<()> {
        let (tx, rx) = std_mpsc::channel();
        self.send(Command::Resize(width, height, tx));
        rx.recv().map_err(|_| CaptureError::Stopped)?
    }

    pub(crate) fn control(&self) -> Control {
        Control(
            self.commands
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
        )
    }

    pub(crate) fn request_keyframe(&self) {
        self.send(Command::Keyframe);
    }

    pub(crate) fn recover_from(&self, index: u64) {
        self.send(Command::Recover(index));
    }

    pub(crate) fn set_bitrate(&self, kbps: u32) {
        self.send(Command::Bitrate(kbps));
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.send(Command::Pause(paused));
    }

    pub(crate) fn set_held(&self, held: Option<Duration>) {
        self.send(Command::Hold(held));
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Control(Weak<std_mpsc::Sender<Command>>);

impl Control {
    fn send(&self, cmd: Command) {
        if let Some(tx) = self.0.upgrade() {
            let _ = tx.send(cmd);
        }
    }

    pub(crate) fn request_keyframe(&self) {
        self.send(Command::Keyframe);
    }

    pub(crate) fn recover_from(&self, index: u64) {
        self.send(Command::Recover(index));
    }
}

/// Unix time of an [`Instant`], for the stamp.
struct WallClock {
    at: Instant,
    unix_ms: u64,
}

impl WallClock {
    fn new() -> Self {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            at: Instant::now(),
            unix_ms,
        }
    }

    fn unix_ms(&self, t: Instant) -> u64 {
        self.unix_ms + t.saturating_duration_since(self.at).as_millis() as u64
    }
}

struct Session {
    display: DisplayId,
    config: VideoConfig,
    encoder: Encoder,
    /// The I420 picture being drawn and encoded.
    image: Vec<u8>,
    frames: mpsc::Sender<EncodedFrame>,
    sched: Scheduler,
    bitrate: BitrateGate,
    backlog: SendBacklog,
    tally: Tally,
    backpressure: Backpressure,
    frame_index: u64,
    /// When the fake display next has a new image.
    next_image: Instant,
    interval: Duration,
    clock: WallClock,
    /// Frames sent and dropped since the last stats line.
    sent: u32,
    dropped: u32,
    stats_since: Instant,
}

/// When the fake display refreshes after the refresh due at `due`, looked at at `now`: one interval
/// on, or one from now if that time has passed too, since a real display doesn't make up for the
/// refreshes a busy PC missed.
fn next_refresh(due: Instant, now: Instant, interval: Duration) -> Instant {
    let next = due + interval;
    if next <= now { now + interval } else { next }
}

fn i420_len(width: u32, height: u32) -> usize {
    width as usize * height as usize * 3 / 2
}

fn new_encoder(config: &VideoConfig) -> Result<Encoder> {
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(config.bitrate_kbps.saturating_mul(1000)))
        .max_frame_rate(FrameRate::from_hz(config.fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        // Every frame comes out: dropping is the pacer's job, as with NVENC.
        .skip_frames(false)
        .scene_change_detect(false)
        .background_detection(false)
        // Keyframes only when asked for, as with NVENC.
        .intra_frame_period(IntraFramePeriod::from_num_frames(0));
    Encoder::with_api_config(OpenH264API::from_source(), cfg)
        .map_err(|e| CaptureError::NoEncoder(format!("OpenH264: {e}")))
}

impl Session {
    fn open(
        display: DisplayId,
        config: VideoConfig,
        frames: mpsc::Sender<EncodedFrame>,
        backlog: SendBacklog,
        tally: Tally,
    ) -> Result<Self> {
        let encoder = new_encoder(&config)?;
        let interval = Duration::from_secs(1000) / REFRESH_MHZ;
        let id = display.0;
        tracing::info!(display = id, ?config, "synthetic capture");
        let now = Instant::now();
        Ok(Self {
            display,
            image: vec![0; i420_len(config.width, config.height)],
            sched: Scheduler::new(config.fps),
            bitrate: BitrateGate::new(config.bitrate_kbps),
            config,
            encoder,
            frames,
            backlog,
            tally,
            backpressure: Backpressure::default(),
            frame_index: 0,
            next_image: now,
            interval,
            clock: WallClock::new(),
            sent: 0,
            dropped: 0,
            stats_since: now,
        })
    }

    fn run(&mut self, commands: &std_mpsc::Receiver<Command>) -> Result<()> {
        loop {
            loop {
                match commands.try_recv() {
                    Ok(cmd) => self.handle(cmd),
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            let now = Instant::now();
            if now >= self.next_image {
                // The fake display refreshed. The picture is drawn when it
                // is encoded, stamped with this time.
                self.tally.new_image();
                self.sched.new_image(now);
                self.next_image = next_refresh(self.next_image, now, self.interval);
            }
            let mut holding = false;
            if self.sched.due(now) {
                let waited = self.backpressure.holding_since().is_some();
                holding = self.backpressure.hold(now, self.backlog.get());
                if waited && !holding {
                    self.tally.frame_held();
                }
                if !holding && let Some(job) = self.sched.poll(now) {
                    if !self.encode(now, job)? {
                        return Ok(());
                    }
                    continue;
                }
            }
            let now = Instant::now();
            let mut wait = self.next_image.saturating_duration_since(now);
            if holding {
                wait = wait.min(HOLD_POLL);
            } else if self.sched.due(now) {
                wait = Duration::ZERO;
            }
            match commands.recv_timeout(wait) {
                Ok(cmd) => self.handle(cmd),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Keyframe => self.sched.request_keyframe(),
            // No reference invalidation in OpenH264: a keyframe repairs.
            Command::Recover(from) => {
                if from < self.frame_index {
                    self.sched.request_keyframe();
                }
            }
            Command::Bitrate(kbps) => {
                self.bitrate.request(kbps);
                self.sched.bitrate_asked(Instant::now(), kbps);
            }
            Command::Pause(paused) => self.sched.set_paused(Instant::now(), paused),
            Command::Hold(held) => self.sched.set_held(Instant::now(), held),
            Command::Resize(width, height, reply) => {
                if (width, height) != (self.config.width, self.config.height) {
                    self.config.width = width;
                    self.config.height = height;
                    self.image = vec![0; i420_len(width, height)];
                    // OpenH264 starts again at the new size with an IDR.
                    self.sched.reset();
                }
                let _ = reply.send(Ok(()));
            }
            Command::Select(id, reply) => {
                let result = find(id).map(|()| {
                    if id != self.display {
                        tracing::info!(display = id.0, "synthetic capture");
                        self.display = id;
                        self.sched.reset();
                    }
                });
                let _ = reply.send(result);
            }
        }
    }

    /// Draws and encodes a frame and hands it off. False once the consumer
    /// has gone away.
    fn encode(&mut self, now: Instant, job: EncodeJob) -> Result<bool> {
        let kbps = if job.idr {
            self.bitrate.take_now()
        } else {
            self.bitrate.take_due(now)
        };
        if let Some(kbps) = kbps {
            self.apply_bitrate(kbps);
            self.bitrate.applied(now, kbps);
            self.tally.set_encoder_kbps(self.config.bitrate_kbps);
        }
        let stamp = Stamp {
            unix_ms: self.clock.unix_ms(job.captured),
            display: self.display.0,
            frame: self.frame_index,
        };
        let (w, h) = (self.config.width as usize, self.config.height as usize);
        stamp::draw(&mut self.image, w, h, &stamp);
        if job.idr {
            self.encoder.force_intra_frame();
        }
        let started = Instant::now();
        let (y, chroma) = self.image.split_at(w * h);
        let (u, v) = chroma.split_at(w * h / 4);
        let source = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
        let encoded = self
            .encoder
            .encode(&source)
            .map_err(|e| CaptureError::Platform(format!("OpenH264 encode: {e}")))?;
        let keyframe = matches!(encoded.frame_type(), FrameType::IDR | FrameType::I);
        let data = encoded.to_vec();
        let encode_ms = started.elapsed().as_secs_f64() * 1000.0;
        if data.is_empty() {
            // The encoder skipped it; nothing to send, no gap to report.
            self.sched.encoded(now, job, true);
            return Ok(true);
        }
        let bytes = data.len();
        let frame = EncodedFrame {
            lane: 0,
            display: self.display,
            codec: VideoCodec::H264,
            frame_index: self.frame_index,
            keyframe,
            recovers_from: None,
            capture_time: mono_micros(job.captured),
            encode_start_time: mono_micros(started),
            encode_done_time: mono_now(),
            width: self.config.width,
            height: self.config.height,
            data: Bytes::from(data),
        };
        self.frame_index += 1;
        let delivered = match self.frames.try_send(frame) {
            Ok(()) => {
                self.sent += 1;
                true
            }
            Err(TrySendError::Full(_)) => {
                // The receiver sees the gap; the next frame is an IDR.
                self.dropped += 1;
                false
            }
            Err(TrySendError::Closed(_)) => return Ok(false),
        };
        self.sched.encoded(now, job, delivered);
        diag!(
            "frame",
            "idx={} idr={} bytes={bytes} enc_ms={encode_ms:.2} out={}",
            stamp.frame,
            keyframe,
            if delivered { "sent" } else { "full" }
        );
        if now.duration_since(self.stats_since) >= Duration::from_secs(5) {
            tracing::debug!(
                sent = self.sent,
                dropped = self.dropped,
                kbps = self.config.bitrate_kbps,
                "synthetic video stats"
            );
            self.sent = 0;
            self.dropped = 0;
            self.stats_since = now;
        }
        Ok(true)
    }

    fn apply_bitrate(&mut self, kbps: u32) {
        use openh264_sys2::{
            ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL,
        };
        let bps = kbps.saturating_mul(1000).min(i32::MAX as u32) as i32;
        let mut ok = true;
        // Raise the ceiling before the target, lower it after. Only the target must take: a
        // ceiling the encoder won't move just leaves its default in place.
        let order = if kbps > self.config.bitrate_kbps {
            [ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_BITRATE]
        } else {
            [ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE]
        };
        for option in order {
            let mut info = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: bps,
            };
            // SAFETY: both options take an SBitrateInfo, which lives for the
            // call; neither changes anything the wrapper relies on.
            let rc = unsafe {
                self.encoder
                    .raw_api()
                    .set_option(option, (&raw mut info).cast())
            };
            tracing::trace!(option, rc, "synthetic encoder bitrate option");
            if option == ENCODER_OPTION_BITRATE {
                ok &= rc == 0;
            }
        }
        if ok {
            self.config.bitrate_kbps = kbps;
        } else {
            tracing::warn!("synthetic encoder refused bitrate {kbps} kbps");
        }
        diag!("cap_cmd", "bitrate kbps={kbps} applied={ok}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 640;
    const H: usize = 360;

    fn config() -> VideoConfig {
        VideoConfig {
            width: W as u32,
            height: H as u32,
            bitrate_kbps: 2000,
            ..Default::default()
        }
    }

    /// A session driven by hand, one refresh at a time, instead of by its thread and the clock.
    struct Driven {
        session: Session,
        frames: mpsc::Receiver<EncodedFrame>,
        now: Instant,
    }

    impl Driven {
        /// With room for `queue` frames nobody has taken.
        fn new(queue: usize) -> Self {
            let (tx, frames) = mpsc::channel(queue);
            Self {
                session: Session::open(
                    DisplayId(1),
                    config(),
                    tx,
                    SendBacklog::default(),
                    Tally::default(),
                )
                .unwrap(),
                frames,
                now: Instant::now(),
            }
        }

        /// The next image arrives, late enough to be due, and is encoded. False once the consumer
        /// has gone.
        fn encode(&mut self) -> bool {
            self.now += Duration::from_millis(100);
            self.session.sched.new_image(self.now);
            let job = self.session.sched.poll(self.now).expect("a frame is due");
            self.session.encode(self.now, job).unwrap()
        }

        /// Encodes the next image and takes its frame.
        fn frame(&mut self) -> EncodedFrame {
            assert!(self.encode());
            self.frames.try_recv().expect("a frame came out")
        }
    }

    #[test]
    fn offers_one_to_four_displays_and_the_first_is_primary() {
        for (asked, got) in [(0, 1), (1, 1), (3, 3), (9, 4)] {
            let d = Displays::new(asked).current;
            assert_eq!(d.len(), got, "asked for {asked}");
            for (i, d) in d.iter().enumerate() {
                assert_eq!(d.id, DisplayId(i as u32));
                assert_eq!(d.primary, i == 0);
            }
        }
    }

    #[test]
    fn a_mode_is_an_even_size_up_to_the_displays_own() {
        let mut d = Displays::new(2);
        let id = DisplayId(1);
        let mut set = |w, h| {
            let m = d.set_mode(id, w, h).unwrap();
            (m.width, m.height, m.changed)
        };
        assert_eq!(set(1280, 720), (1280, 720, false));
        assert_eq!(set(801, 601), (800, 600, true));
        assert_eq!(set(800, 600), (800, 600, false));
        assert_eq!(set(1, 1), (640, 360, true));
        // Its own size stays the limit, not the one it has now.
        assert_eq!(set(4000, 4000), (1280, 720, true));
    }

    #[test]
    fn restoring_gives_a_display_its_own_size_back() {
        let mut d = Displays::new(2);
        d.set_mode(DisplayId(0), 1024, 768).unwrap();
        d.set_mode(DisplayId(1), 800, 600).unwrap();
        d.restore_mode(DisplayId(1)).unwrap();
        let sizes: Vec<_> = d.current.iter().map(|d| (d.width, d.height)).collect();
        assert_eq!(sizes, [(1024, 768), (1280, 720)]);
    }

    #[test]
    fn a_display_that_is_not_there_is_an_error() {
        let mut d = Displays::new(1);
        let id = DisplayId(1);
        assert!(matches!(
            d.set_mode(id, 800, 600),
            Err(CaptureError::DisplayNotFound(DisplayId(1)))
        ));
        assert!(d.restore_mode(id).is_err());
    }

    #[test]
    fn refreshes_keep_their_grid_unless_one_was_missed() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(next_refresh(t, t, ms(16)), t + ms(16));
        // Looked at a little late: the grid doesn't move.
        assert_eq!(next_refresh(t, t + ms(5), ms(16)), t + ms(16));
        // So late that the next one passed too: no burst to catch up.
        assert_eq!(next_refresh(t, t + ms(16), ms(16)), t + ms(32));
        assert_eq!(next_refresh(t, t + ms(100), ms(16)), t + ms(116));
    }

    #[test]
    fn the_wall_clock_follows_the_instants_it_is_given() {
        let c = WallClock::new();
        assert_eq!(c.unix_ms(c.at), c.unix_ms);
        assert_eq!(c.unix_ms(c.at + Duration::from_secs(2)), c.unix_ms + 2000);
    }

    #[test]
    fn encodes_h264_only() {
        for codec in [VideoCodec::H265, VideoCodec::Av1] {
            let config = VideoConfig { codec, ..config() };
            let (tx, _frames) = mpsc::channel(1);
            let started = PipelineHandle::start(
                DisplayId(0),
                config,
                tx,
                SendBacklog::default(),
                Tally::default(),
            );
            assert!(matches!(started, Err(CaptureError::NoEncoder(_))));
        }
    }

    #[test]
    fn keyframes_come_first_and_when_asked_for() {
        let mut d = Driven::new(1);
        let first = d.frame();
        assert!(first.keyframe);
        assert_eq!((first.width, first.height), (W as u32, H as u32));
        assert_eq!(first.display, DisplayId(1));
        assert!(!d.frame().keyframe);

        d.session.handle(Command::Keyframe);
        assert!(d.frame().keyframe);
        assert!(!d.frame().keyframe);

        // Frames 0 to 3 are out: a repair from frame 4 on is for nothing the browser misses.
        d.session.handle(Command::Recover(4));
        assert!(!d.frame().keyframe);
        d.session.handle(Command::Recover(4));
        let repair = d.frame();
        assert!(repair.keyframe);
        assert_eq!(repair.frame_index, 5);
    }

    #[test]
    fn a_frame_is_stamped_with_its_display_number_and_capture_time() {
        let mut d = Driven::new(1);
        d.frame();
        d.frame();
        let stamp = Stamp::read(&d.session.image[..W * H], W).expect("crc");
        assert_eq!((stamp.display, stamp.frame), (1, 1));
        let captured = d.session.clock.unix_ms(d.now);
        assert_eq!(stamp.unix_ms, captured & 0xffff_ffff);
    }

    #[test]
    fn a_frame_the_consumer_has_no_room_for_is_a_gap_and_then_a_keyframe() {
        let mut d = Driven::new(1);
        assert!(d.encode());
        assert!(d.encode(), "a full queue is no reason to stop");
        assert_eq!(d.frames.try_recv().unwrap().frame_index, 0);
        let next = d.frame();
        assert_eq!(next.frame_index, 2);
        assert!(next.keyframe);
    }

    #[test]
    fn ends_when_the_consumer_has_gone() {
        let mut d = Driven::new(1);
        d.frames.close();
        assert!(!d.encode());
    }

    #[test]
    fn a_new_size_starts_with_a_keyframe() {
        let mut d = Driven::new(1);
        d.frame();
        d.frame();
        let (tx, rx) = std_mpsc::channel();
        d.session.handle(Command::Resize(800, 600, tx));
        rx.try_recv().unwrap().unwrap();
        assert!(!d.session.sched.due(d.now), "the old image is gone");
        let f = d.frame();
        assert!(f.keyframe);
        assert_eq!((f.width, f.height), (800, 600));

        // The size it has already changes nothing.
        let (tx, rx) = std_mpsc::channel();
        d.session.handle(Command::Resize(800, 600, tx));
        rx.try_recv().unwrap().unwrap();
        assert!(!d.frame().keyframe);
    }

    #[test]
    fn a_bitrate_reaches_the_encoder_with_the_next_frame() {
        let mut d = Driven::new(1);
        d.frame();
        d.session.handle(Command::Bitrate(1000));
        assert_eq!(d.session.config.bitrate_kbps, 2000);
        d.frame();
        assert_eq!(d.session.config.bitrate_kbps, 1000);
        assert_eq!(d.session.tally.take().encoder_kbps, 1000);
    }
}
