//! Display capture and hardware video encode for the host.
//!
//! # Time to first frame (GOAL-50 lever L1)
//!
//! Opening a pipeline used to start with the hardware-encoder probe: a D3D11 device and an NVENC
//! session per GPU, about 170 ms on an RTX 3080, paid by the first connection inside its time to
//! first frame. [`warm_encoders`] now runs that probe once when the host starts, on a thread of its
//! own, and every later open reuses it. The result is only thrown away when it can be stale: a
//! pipeline opened on a GPU the probe never saw (a new GPU, or a driver update or reset, both of
//! which give the adapter a new LUID), a pipeline opened on a GPU whose probe failed (at boot the
//! GPU or its driver may not be ready yet; at most [`FAILED_REPROBES`] times, so a GPU that always
//! fails is not probed on every open), or an open where no encoder started (once per GPU until an
//! encoder opens on it, so a GPU whose probe works but whose encoder never opens, such as one out
//! of NVENC sessions, is not probed on every open either; see [`encoder_open_failed`]). The probe
//! also no longer opens the same GPU more than once when DXGI lists it several times.
//!
//! The probe only reads what each GPU can encode: it opens a D3D11 device and an NVENC or Media
//! Foundation session per GPU to list codecs, and duplicates no display, reads no pixels and
//! encodes nothing. So running it at host start, before any browser paired, is outside the rule
//! that nothing is captured or encoded before a paired session (GOAL-50 G-D2, settled by G-D19).
//! Capture and encode still start only for an authenticated paired signaling session.
//!
//! A probe holds the cache's lock, so [`encoders`] can block for one, and so can opening a
//! pipeline, which may probe again. Callers on an async runtime run both with `block_in_place` or
//! on a blocking thread: the host's media loop calls [`encoders`] and [`VideoPipeline::start`]
//! only that way, and resizes or display switches, which can open an encoder on the pipeline's own
//! thread, wait for it under `block_in_place` too.
//!
//! **Measurement switch:** `WS_G50_TTFF=old` (read once, see [`ttff_old`]) restores the previous
//! behaviour exactly: the probe runs on first use, inside the first pipeline open, is never
//! re-run, and probes every adapter DXGI lists. It exists so one binary can run both arms of a
//! paired comparison (GOAL-50 G-D14); the host reads the same switch for its own part of the
//! lever.

#[cfg_attr(not(windows), allow(dead_code))]
mod bitstream;
pub mod caps;
#[cfg(any(windows, target_os = "linux"))]
mod encode;
#[cfg(any(windows, target_os = "linux"))]
#[doc(hidden)]
pub mod experiment;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod layout;
#[cfg(target_os = "linux")]
mod linux;
pub mod modes;
#[cfg(any(windows, target_os = "linux"))]
mod nvenc;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod pacing;
#[cfg(any(windows, target_os = "linux"))]
mod session;
#[cfg(feature = "synthetic")]
pub mod synthetic;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod tuning;
#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use win as platform;

use std::sync::atomic::{AtomicU32, Ordering};

use thiserror::Error;
use tokio::sync::mpsc;
use ws_proto::lock::IgnorePoison;
use ws_proto::{DisplayId, DisplayInfo, EncodedFrame, SendBacklog, VideoCodec, VideoConfig};

/// SDP `a=fmtp` parameters describing what the encoder produces, for the transport's offer.
pub fn sdp_fmtp(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => {
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c34"
        }
        VideoCodec::H265 => "profile-id=1;tier-flag=0;level-id=153",
        VideoCodec::Av1 => "profile=0;level-idx=13;tier=0",
    }
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("display capture is not supported on this platform")]
    Unsupported,
    #[error("display {0:?} not found")]
    DisplayNotFound(DisplayId),
    #[error("no supported hardware encoder found: {0}")]
    NoEncoder(String),
    #[error("invalid video config: {0}")]
    InvalidConfig(String),
    #[error("capture pipeline stopped")]
    Stopped,
    #[error("{0}")]
    Platform(String),
}

pub type Result<T> = std::result::Result<T, CaptureError>;

/// Whether `WS_G50_TTFF=old` asked for the time-to-first-frame behaviour from before GOAL-50
/// lever L1 (see the crate docs). Read once per process, so both arms of a paired run are set by
/// the environment the host starts with.
pub fn ttff_old() -> bool {
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OLD.get_or_init(|| {
        let old = is_old(std::env::var("WS_G50_TTFF").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_TTFF old={old}");
        old
    })
}

/// Whether a measurement switch's value selects the old arm.
fn is_old(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("old"))
}

/// What one platform probe found.
#[derive(Debug, Default)]
pub(crate) struct ProbeResult {
    pub(crate) found: Vec<caps::EncoderInfo>,
    /// Every GPU the probe looked at, by adapter LUID (Windows; empty elsewhere).
    pub(crate) adapters: Vec<u64>,
    /// Those of `adapters` whose NVENC or Media Foundation probe returned an error rather than a
    /// list, which may only mean the GPU was not ready yet.
    pub(crate) failed: Vec<u64>,
}

/// One probe's result, as cached.
struct Probed {
    found: &'static [caps::EncoderInfo],
    adapters: Vec<u64>,
    failed: Vec<u64>,
}

/// Why a cached probe result can't be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stale {
    /// A pipeline opens on a GPU the probe never saw.
    NewAdapter,
    /// A pipeline opens on a GPU whose probe failed.
    ProbeFailed,
    /// An encoder was tried and none started.
    OpenFailed,
}

impl Stale {
    fn name(self) -> &'static str {
        match self {
            Self::NewAdapter => "new_adapter",
            Self::ProbeFailed => "probe_failed",
            Self::OpenFailed => "open_failed",
        }
    }
}

/// How many times a GPU whose probe failed is probed again over the host's life. Enough to get
/// past a GPU that was not ready when the host started; a GPU whose probe always fails would
/// otherwise add a probe to every pipeline open. A failed open has its own bound (see
/// [`CacheState::open_failed`]).
const FAILED_REPROBES: u32 = 2;

/// See [`EncoderCache`].
#[derive(Default)]
struct CacheState {
    /// `None` before the first probe and after [`forget_encoders`].
    probed: Option<Probed>,
    /// Probes run for [`Stale::ProbeFailed`] so far.
    failed_reprobes: u32,
    /// GPUs (adapter LUIDs) where a failed open already dropped the cached result, since an encoder
    /// last opened on them: another failed open there keeps it. A probe that works is no sign the
    /// open will, so only an open that works lets that GPU drop it again; otherwise a GPU whose
    /// probe works and whose encoder never opens would probe on every open.
    open_failed: Vec<u64>,
}

/// The last probe's result.
///
/// A mutex rather than a `OnceLock` so a stale result can be replaced. Probing happens with the
/// lock held, so a pipeline opening while [`warm_encoders`] is still probing waits for that probe
/// instead of starting a second one. Each result is leaked to keep [`encoders`]' `'static`
/// signature: a probe runs once per process plus once per stale result, so that is a few small
/// vectors over the host's life.
struct EncoderCache(std::sync::Mutex<CacheState>);

impl EncoderCache {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(CacheState {
            probed: None,
            failed_reprobes: 0,
            open_failed: Vec::new(),
        }))
    }

    /// The cached result, probing with `probe` first when there is none or when `stale` (with the
    /// new behaviour only) names a reason the cached one can't be trusted.
    fn get(
        &self,
        old: bool,
        stale: impl FnOnce(&Probed) -> Option<Stale>,
        probe: impl FnOnce() -> ProbeResult,
    ) -> &'static [caps::EncoderInfo] {
        let mut state = self.0.lock().ignore_poison();
        if let Some(probed) = state.probed.as_ref() {
            match stale(probed).filter(|_| !old) {
                None => return probed.found,
                Some(Stale::ProbeFailed) if state.failed_reprobes >= FAILED_REPROBES => {
                    return probed.found;
                }
                Some(why) => {
                    if why == Stale::ProbeFailed {
                        state.failed_reprobes += 1;
                    }
                    tracing::debug!(
                        "encoder probe result is stale ({}); probing again",
                        why.name()
                    );
                    ws_diag::diag!("encoder_probe_stale", "why={}", why.name());
                }
            }
        }
        let started = std::time::Instant::now();
        let ProbeResult {
            found,
            adapters,
            failed,
        } = probe();
        let found: &'static [caps::EncoderInfo] = Box::leak(found.into_boxed_slice());
        ws_diag::diag!(
            "encoder_probe",
            "ms={:.2} found={} adapters={} thread={} failed={}",
            started.elapsed().as_secs_f64() * 1000.0,
            found.len(),
            adapters.len(),
            std::thread::current().name().unwrap_or("?"),
            failed.len()
        );
        state.probed = Some(Probed {
            found,
            adapters,
            failed,
        });
        found
    }

    /// An encoder was tried on the GPU with LUID `adapter` and none started: drops the cached
    /// result, unless `old` or a failed open on that GPU already did (see
    /// [`CacheState::open_failed`]).
    fn open_failed(&self, old: bool, adapter: u64) {
        if old {
            return;
        }
        let why = Stale::OpenFailed;
        let mut state = self.0.lock().ignore_poison();
        if state.open_failed.contains(&adapter) {
            tracing::debug!(
                "encoder did not open again on a GPU probed since its last failed open; \
                 keeping the probe result"
            );
            return;
        }
        state.open_failed.push(adapter);
        if state.probed.take().is_some() {
            tracing::debug!(
                "encoder probe result is stale ({}); probing again on next use",
                why.name()
            );
            ws_diag::diag!("encoder_probe_stale", "why={}", why.name());
        }
    }

    /// An encoder started on the GPU with LUID `adapter`: a later failed open there may drop the
    /// cached result again.
    fn opened(&self, adapter: u64) {
        let mut state = self.0.lock().ignore_poison();
        state.open_failed.retain(|&a| a != adapter);
    }
}

static ENCODERS: EncoderCache = EncoderCache::new();

/// Probes this platform's encoders, and lists the adapters it looked at.
fn probe_platform() -> ProbeResult {
    #[cfg(windows)]
    {
        win::probe_encoders()
    }
    #[cfg(target_os = "linux")]
    {
        ProbeResult {
            found: linux::probe_encoders(),
            ..Default::default()
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        ProbeResult::default()
    }
}

/// The hardware encoders on this PC. The first call probes them, and later calls reuse that result
/// until it is found stale (see the crate docs). Empty when none were found or the platform has no
/// probe. Can block for a probe (see the crate docs).
pub fn encoders() -> &'static [caps::EncoderInfo] {
    ENCODERS.get(ttff_old(), |_| None, probe_platform)
}

/// Why the cached probe can't be trusted for a pipeline on the GPU with LUID `adapter`.
fn stale_for(adapter: u64) -> impl FnOnce(&Probed) -> Option<Stale> {
    move |p| {
        if !p.adapters.contains(&adapter) {
            Some(Stale::NewAdapter)
        } else if p.failed.contains(&adapter) {
            Some(Stale::ProbeFailed)
        } else {
            None
        }
    }
}

/// [`encoders`], probing again first if the last probe never saw the GPU with LUID `adapter` (that
/// GPU is new, or its driver was updated or reset since) or its probe of that GPU failed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encoders_on(adapter: u64) -> &'static [caps::EncoderInfo] {
    ENCODERS.get(ttff_old(), stale_for(adapter), probe_platform)
}

/// An encoder was tried on the GPU with LUID `adapter` and none started: marks the probe's result
/// stale, so the next [`encoders`] call probes again, at most once per GPU until an encoder opens
/// on it ([`encoder_opened`]). Does nothing with `WS_G50_TTFF=old`, which never re-probes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encoder_open_failed(adapter: u64) {
    ENCODERS.open_failed(ttff_old(), adapter);
}

/// An encoder started on the GPU with LUID `adapter` (see [`encoder_open_failed`]).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encoder_opened(adapter: u64) {
    ENCODERS.opened(adapter);
}

/// Probes the hardware encoders on a thread of its own, so the first connection finds the result
/// ready instead of paying for the probe inside its time to first frame. Call once when the host
/// starts. Does nothing with `WS_G50_TTFF=old`, which probes on first use.
///
/// The probe opens a D3D11 device and an NVENC or Media Foundation session per GPU only long
/// enough to read their capabilities: no display is duplicated, no pixels are read and nothing is
/// encoded, so this stays inside the rule that capture and encode wait for a paired browser (see
/// the crate docs, GOAL-50 G-D19).
pub fn warm_encoders() {
    if ttff_old() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("ws-encoder-warm".into())
        .spawn(|| {
            encoders();
        });
    if let Err(e) = spawned {
        tracing::debug!("encoder probe thread: {e}; probing on first use");
    }
}

/// Lists every display the host can capture.
pub fn list_displays() -> Result<Vec<DisplayInfo>> {
    #[cfg(feature = "synthetic")]
    if synthetic::enabled() {
        return synthetic::list_displays();
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        platform::list_displays()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(CaptureError::Unsupported)
    }
}

/// Switches `display`'s desktop to the largest resolution it supports that fits in `width` x
/// `height`, keeping the refresh rate where it can, and returns the size chosen and whether the
/// mode actually changed.
pub fn set_display_mode(display: DisplayId, width: u32, height: u32) -> Result<ModeChange> {
    #[cfg(feature = "synthetic")]
    if synthetic::enabled() {
        return synthetic::set_display_mode(display, width, height);
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        platform::set_display_mode(display, width, height)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (display, width, height);
        Err(CaptureError::Unsupported)
    }
}

/// Puts `display` back to its saved resolution.
pub fn restore_display_mode(display: DisplayId) -> Result<()> {
    #[cfg(feature = "synthetic")]
    if synthetic::enabled() {
        return synthetic::restore_display_mode(display);
    }
    #[cfg(any(windows, target_os = "linux"))]
    {
        platform::restore_display_mode(display)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = display;
        Err(CaptureError::Unsupported)
    }
}

/// The connector behind a display, for changing its mode through the desktop session.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connector {
    /// The kernel's name, e.g. `HDMI-A-1`.
    pub name: String,
    pub edid: Option<Vec<u8>>,
}

/// The connector that drives `display`.
#[cfg(target_os = "linux")]
pub fn connector(display: DisplayId) -> Result<Connector> {
    let output = linux::display::find(display)?;
    Ok(Connector {
        name: output.connector,
        edid: output.edid,
    })
}

/// What [`set_display_mode`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeChange {
    pub width: u32,
    pub height: u32,
    /// False when the display was already in that mode.
    pub changed: bool,
}

fn validate(config: &VideoConfig) -> Result<()> {
    let bad = |m: &str| Err(CaptureError::InvalidConfig(m.into()));
    if config.width == 0 || config.height == 0 || config.width % 2 != 0 || config.height % 2 != 0 {
        return bad("width and height must be even and non-zero");
    }
    if config.width > 8192 || config.height > 8192 {
        return bad("width and height must be at most 8192");
    }
    if !(1..=240).contains(&config.fps) {
        return bad("fps must be 1..=240");
    }
    if !(100..=500_000).contains(&config.bitrate_kbps) {
        return bad("bitrate must be 100..=500000 kbps");
    }
    Ok(())
}

/// What a pipeline did since it was last asked, from [`VideoPipeline::take_stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineStats {
    /// New desktop images, encoded or not: a still desktop has none, whatever is repeated.
    pub images: u32,
    /// Frames that had to wait for the transport's send queue before they were encoded.
    pub held: u32,
    /// The bitrate the encoder runs at now. A change waits for the next frame, up to a second on a
    /// still desktop, and an encoder can refuse one.
    pub encoder_kbps: u32,
}

/// [`PipelineStats`] on their way from the capture thread.
#[derive(Debug, Clone, Default)]
struct Tally(std::sync::Arc<TallyCells>);

#[derive(Debug, Default)]
struct TallyCells {
    images: AtomicU32,
    held: AtomicU32,
    encoder_kbps: AtomicU32,
}

#[cfg_attr(
    not(any(windows, target_os = "linux", feature = "synthetic")),
    allow(dead_code)
)]
impl Tally {
    fn new_image(&self) {
        self.0.images.fetch_add(1, Ordering::Relaxed);
    }

    fn frame_held(&self) {
        self.0.held.fetch_add(1, Ordering::Relaxed);
    }

    fn set_encoder_kbps(&self, kbps: u32) {
        self.0.encoder_kbps.store(kbps, Ordering::Relaxed);
    }

    fn take(&self) -> PipelineStats {
        PipelineStats {
            images: self.0.images.swap(0, Ordering::Relaxed),
            held: self.0.held.swap(0, Ordering::Relaxed),
            encoder_kbps: self.0.encoder_kbps.load(Ordering::Relaxed),
        }
    }
}

/// The running pipeline: the platform's, or the synthetic source's.
enum Pipeline {
    #[cfg(any(windows, target_os = "linux"))]
    Platform(session::PipelineHandle),
    #[cfg(feature = "synthetic")]
    Synthetic(synthetic::PipelineHandle),
}

#[derive(Clone)]
enum Control {
    #[cfg(any(windows, target_os = "linux"))]
    Platform(session::Control),
    #[cfg(feature = "synthetic")]
    Synthetic(synthetic::Control),
}

/// Handle to a running capture + encode pipeline.
pub struct VideoPipeline {
    inner: Pipeline,
    tally: Tally,
}

#[cfg_attr(
    not(any(windows, target_os = "linux", feature = "synthetic")),
    allow(unused_variables, unreachable_code)
)]
impl VideoPipeline {
    /// Starts capturing `display` and encoding at `config`'s size, rate and bitrate.
    pub fn start(
        display: DisplayId,
        config: VideoConfig,
        max: (u32, u32),
        frames: mpsc::Sender<EncodedFrame>,
        backlog: SendBacklog,
    ) -> Result<Self> {
        validate(&config)?;
        let tally = Tally::default();
        tally.set_encoder_kbps(config.bitrate_kbps);
        #[cfg(feature = "synthetic")]
        if synthetic::enabled() {
            let _ = max;
            return Ok(Self {
                inner: Pipeline::Synthetic(synthetic::PipelineHandle::start(
                    display,
                    config,
                    frames,
                    backlog,
                    tally.clone(),
                )?),
                tally,
            });
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            Ok(Self {
                inner: Pipeline::Platform(platform::start(
                    display,
                    config,
                    max,
                    frames,
                    backlog,
                    tally.clone(),
                )?),
                tally,
            })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (display, max, frames, backlog, tally);
            Err(CaptureError::Unsupported)
        }
    }

    /// Changes the stream size, in place where the encoder can, else by opening a new encoder on
    /// the pipeline's thread.
    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        validate(&VideoConfig {
            width,
            height,
            ..Default::default()
        })?;
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.resize(width, height),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.resize(width, height),
        }
    }

    /// A handle for keyframe and repair requests that any thread can hold.
    pub fn control(&self) -> VideoControl {
        VideoControl {
            inner: match self.inner {
                #[cfg(any(windows, target_os = "linux"))]
                Pipeline::Platform(ref p) => Control::Platform(p.control()),
                #[cfg(feature = "synthetic")]
                Pipeline::Synthetic(ref p) => Control::Synthetic(p.control()),
            },
        }
    }

    /// Switches capture to another display without changing the stream's size or codec.
    pub fn select_display(&self, display: DisplayId) -> Result<()> {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.select_display(display),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.select_display(display),
        }
    }

    /// Forces the next frame to be an IDR.
    pub fn request_keyframe(&self) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.request_keyframe(),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.request_keyframe(),
        }
    }

    /// Frames from `index` on never reached the browser: the next frame must build only on frames
    /// before it.
    pub fn recover_from(&self, index: u64) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.recover_from(index),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.recover_from(index),
        }
    }

    /// Changes the target bitrate without restarting the encoder.
    pub fn set_bitrate(&self, kbps: u32) {
        let kbps = kbps.clamp(100, 500_000);
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.set_bitrate(kbps),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.set_bitrate(kbps),
        }
    }

    /// What the pipeline did since the last call, for the host's stats once a second.
    pub fn take_stats(&self) -> PipelineStats {
        self.tally.take()
    }

    /// Stops encoding while keeping the capture and the encoder open, or starts it again: the
    /// first frame after a pause is a keyframe of the newest desktop image, encoded as soon as the
    /// capture thread sees the request (within about a frame). A bitrate change or a keyframe asked
    /// for during the pause goes in with that frame.
    pub fn set_paused(&self, paused: bool) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.set_paused(paused),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.set_paused(paused),
        }
    }

    /// Encodes only the keyframes asked for (and a new pipeline's first frame) for at most `held`,
    /// or everything again: the next frame then refers to the last keyframe.
    pub fn set_held(&self, held: Option<std::time::Duration>) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Pipeline::Platform(ref p) => p.set_held(held),
            #[cfg(feature = "synthetic")]
            Pipeline::Synthetic(ref p) => p.set_held(held),
        }
    }
}

/// See [`VideoPipeline::control`].
#[derive(Clone)]
pub struct VideoControl {
    inner: Control,
}

#[cfg_attr(
    not(any(windows, target_os = "linux", feature = "synthetic")),
    allow(unused_variables, unreachable_code)
)]
impl VideoControl {
    /// Forces the next frame to be an IDR.
    pub fn request_keyframe(&self) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Control::Platform(ref c) => c.request_keyframe(),
            #[cfg(feature = "synthetic")]
            Control::Synthetic(ref c) => c.request_keyframe(),
        }
    }

    /// See [`VideoPipeline::recover_from`].
    pub fn recover_from(&self, index: u64) {
        match self.inner {
            #[cfg(any(windows, target_os = "linux"))]
            Control::Platform(ref c) => c.recover_from(index),
            #[cfg(feature = "synthetic")]
            Control::Synthetic(ref c) => c.recover_from(index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_odd_sizes() {
        let mut c = VideoConfig::default();
        assert!(validate(&c).is_ok());
        c.width = 1921;
        assert!(validate(&c).is_err());
    }

    #[test]
    fn only_old_selects_the_old_arm() {
        assert!(is_old(Some("old")));
        assert!(is_old(Some(" OLD ")));
        assert!(!is_old(None));
        assert!(!is_old(Some("")));
        assert!(!is_old(Some("new")));
        assert!(!is_old(Some("0")));
    }

    fn info(adapter: &str) -> caps::EncoderInfo {
        caps::EncoderInfo {
            backend: caps::EncoderBackend::Nvenc,
            adapter: adapter.into(),
            codecs: Vec::new(),
        }
    }

    /// A probe that counts its runs and reports `adapters`, of which `failed` failed.
    fn prober<'a>(
        runs: &'a std::cell::Cell<u32>,
        adapters: &[u64],
        failed: &[u64],
    ) -> impl FnOnce() -> ProbeResult + 'a {
        let (adapters, failed) = (adapters.to_vec(), failed.to_vec());
        move || {
            runs.set(runs.get() + 1);
            ProbeResult {
                found: vec![info(&format!("probe {}", runs.get()))],
                adapters,
                failed,
            }
        }
    }

    #[test]
    fn the_probe_runs_once_and_again_only_when_stale() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[7], &[]))[0].adapter,
            "probe 1"
        );
        // Reused, whoever asks and for a GPU it saw.
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[7], &[]))[0].adapter,
            "probe 1"
        );
        assert_eq!(
            cache.get(false, stale_for(7), prober(&runs, &[7], &[]))[0].adapter,
            "probe 1"
        );
        assert_eq!(runs.get(), 1);
        // A GPU the probe never saw (new, or its driver was reset) probes again.
        assert_eq!(
            cache.get(false, stale_for(9), prober(&runs, &[9], &[]))[0].adapter,
            "probe 2"
        );
        assert_eq!(
            cache.get(false, stale_for(9), prober(&runs, &[9], &[]))[0].adapter,
            "probe 2"
        );
        // So does a failed open.
        cache.open_failed(false, 9);
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[9], &[]))[0].adapter,
            "probe 3"
        );
        assert_eq!(runs.get(), 3);
    }

    #[test]
    fn a_gpu_whose_probe_failed_is_probed_again_a_few_times() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        // At boot, GPU 7's NVENC probe failed; GPU 8's worked.
        cache.get(false, |_| None, prober(&runs, &[7, 8], &[7]));
        // A pipeline on GPU 8 trusts it.
        cache.get(false, stale_for(8), prober(&runs, &[7, 8], &[7]));
        assert_eq!(runs.get(), 1);
        // One on GPU 7 probes again: it may be ready now.
        cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        assert_eq!(runs.get(), 2);
        // It was, so it is trusted from then on.
        cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        assert_eq!(runs.get(), 2);

        // A GPU that always fails is probed again FAILED_REPROBES times in all, not on every open.
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        cache.get(false, |_| None, prober(&runs, &[7], &[7]));
        for _ in 0..10 {
            cache.get(false, stale_for(7), prober(&runs, &[7], &[7]));
        }
        assert_eq!(runs.get(), 1 + FAILED_REPROBES);
        // A new GPU still probes.
        cache.get(false, stale_for(9), prober(&runs, &[7, 9], &[7]));
        assert_eq!(runs.get(), 2 + FAILED_REPROBES);
    }

    #[test]
    fn a_failed_open_probes_again_once_per_gpu_until_an_encoder_opens_there() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        cache.get(false, |_| None, prober(&runs, &[7, 8], &[]));
        // GPU 7's encoder did not open: the probe may be out of date.
        cache.open_failed(false, 7);
        cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        assert_eq!(runs.get(), 2);
        // The probe worked but the encoder still does not open (out of NVENC sessions, say): not
        // probed on every open.
        for _ in 0..10 {
            cache.open_failed(false, 7);
            cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        }
        assert_eq!(runs.get(), 2);
        // Another GPU has its own allowance.
        cache.open_failed(false, 8);
        cache.get(false, stale_for(8), prober(&runs, &[7, 8], &[]));
        assert_eq!(runs.get(), 3);
        // Once an encoder opens on GPU 7, a later failure there probes again, once.
        cache.opened(7);
        cache.open_failed(false, 7);
        cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        cache.open_failed(false, 7);
        cache.get(false, stale_for(7), prober(&runs, &[7, 8], &[]));
        assert_eq!(runs.get(), 4);
    }

    #[test]
    fn the_old_arm_probes_once_per_process_and_never_again() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        assert_eq!(
            cache.get(true, stale_for(9), prober(&runs, &[7], &[7]))[0].adapter,
            "probe 1"
        );
        assert_eq!(
            cache.get(true, stale_for(9), prober(&runs, &[7], &[7]))[0].adapter,
            "probe 1"
        );
        // Not even for a GPU whose probe failed.
        assert_eq!(
            cache.get(true, stale_for(7), prober(&runs, &[7], &[7]))[0].adapter,
            "probe 1"
        );
        cache.open_failed(true, 7);
        assert_eq!(
            cache.get(true, |_| None, prober(&runs, &[7], &[]))[0].adapter,
            "probe 1"
        );
        assert_eq!(runs.get(), 1);
    }
}
