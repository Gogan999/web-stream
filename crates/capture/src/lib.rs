//! Display capture and hardware video encode for the host.
//!
//! # Time to first frame (GOAL-50 lever L1)
//!
//! Opening a pipeline used to start with the hardware-encoder probe: a D3D11 device and an NVENC
//! session per GPU, about 170 ms on an RTX 3080, paid by the first connection inside its time to
//! first frame. [`warm_encoders`] now runs that probe once when the host starts, on a thread of its
//! own, and every later open reuses it. The result is only thrown away when it can be stale: a
//! pipeline opened on a GPU the probe never saw (a new GPU, or a driver update or reset, both of
//! which give the adapter a new LUID), or an open where no encoder started. The probe also no
//! longer opens the same GPU more than once when DXGI lists it several times.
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

use thiserror::Error;
use tokio::sync::mpsc;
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

/// One probe's result.
struct Probed {
    found: &'static [caps::EncoderInfo],
    /// Every GPU the probe looked at, by adapter LUID (Windows; empty elsewhere).
    adapters: Vec<u64>,
}

/// The last probe's result; `None` before the first probe and after [`forget_encoders`].
///
/// A mutex rather than a `OnceLock` so a stale result can be replaced. Probing happens with the
/// lock held, so a pipeline opening while [`warm_encoders`] is still probing waits for that probe
/// instead of starting a second one. Each result is leaked to keep [`encoders`]' `'static`
/// signature: a probe runs once per process plus once per stale result, so that is a few small
/// vectors over the host's life.
struct EncoderCache(std::sync::Mutex<Option<Probed>>);

impl EncoderCache {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    /// The cached result, probing with `probe` first when there is none or when `stale` (with the
    /// new behaviour only) names a reason the cached one can't be trusted.
    fn get(
        &self,
        old: bool,
        stale: impl FnOnce(&Probed) -> Option<&'static str>,
        probe: impl FnOnce() -> (Vec<caps::EncoderInfo>, Vec<u64>),
    ) -> &'static [caps::EncoderInfo] {
        let mut cached = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(probed) = cached.as_ref() {
            match stale(probed).filter(|_| !old) {
                None => return probed.found,
                Some(why) => {
                    tracing::debug!("encoder probe result is stale ({why}); probing again");
                    ws_diag::diag!("encoder_probe_stale", "why={why}");
                }
            }
        }
        let started = std::time::Instant::now();
        let (found, adapters) = probe();
        let found: &'static [caps::EncoderInfo] = Box::leak(found.into_boxed_slice());
        ws_diag::diag!(
            "encoder_probe",
            "ms={:.2} found={} adapters={} thread={}",
            started.elapsed().as_secs_f64() * 1000.0,
            found.len(),
            adapters.len(),
            std::thread::current().name().unwrap_or("?")
        );
        *cached = Some(Probed { found, adapters });
        found
    }

    /// Drops the cached result, unless `old`.
    fn forget(&self, old: bool, why: &str) {
        if old {
            return;
        }
        let mut cached = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if cached.take().is_some() {
            tracing::debug!("encoder probe result is stale ({why}); probing again on next use");
            ws_diag::diag!("encoder_probe_stale", "why={why}");
        }
    }
}

static ENCODERS: EncoderCache = EncoderCache::new();

/// Probes this platform's encoders, and lists the adapters it looked at.
fn probe_platform() -> (Vec<caps::EncoderInfo>, Vec<u64>) {
    #[cfg(windows)]
    {
        win::probe_encoders()
    }
    #[cfg(target_os = "linux")]
    {
        (linux::probe_encoders(), Vec::new())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        (Vec::new(), Vec::new())
    }
}

/// The hardware encoders on this PC. The first call probes them, and later calls reuse that result
/// until it is found stale (see the crate docs). Empty when none were found or the platform has no
/// probe.
pub fn encoders() -> &'static [caps::EncoderInfo] {
    ENCODERS.get(ttff_old(), |_| None, probe_platform)
}

/// [`encoders`], probing again first if the last probe never saw the GPU with LUID `adapter`: that
/// GPU is new, or its driver was updated or reset since.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encoders_on(adapter: u64) -> &'static [caps::EncoderInfo] {
    ENCODERS.get(
        ttff_old(),
        |p| (!p.adapters.contains(&adapter)).then_some("new_adapter"),
        probe_platform,
    )
}

/// Marks the probe's result stale, so the next [`encoders`] call probes again. Does nothing with
/// `WS_G50_TTFF=old`, which never re-probes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn forget_encoders(why: &str) {
    ENCODERS.forget(ttff_old(), why);
}

/// Probes the hardware encoders on a thread of its own, so the first connection finds the result
/// ready instead of paying for the probe inside its time to first frame. Call once when the host
/// starts. Does nothing with `WS_G50_TTFF=old`, which probes on first use.
///
/// The probe opens a D3D11 device and an NVENC session per GPU only long enough to read their
/// capabilities: nothing is captured or encoded, so this stays inside the rule that capture and
/// encode wait for a paired browser.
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
        #[cfg(feature = "synthetic")]
        if synthetic::enabled() {
            let _ = max;
            return Ok(Self {
                inner: Pipeline::Synthetic(synthetic::PipelineHandle::start(
                    display, config, frames, backlog,
                )?),
            });
        }
        #[cfg(any(windows, target_os = "linux"))]
        {
            Ok(Self {
                inner: Pipeline::Platform(platform::start(display, config, max, frames, backlog)?),
            })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (display, max, frames, backlog);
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

    /// A probe that counts its runs and reports `adapters`.
    fn prober(
        runs: &std::cell::Cell<u32>,
        adapters: &[u64],
    ) -> impl FnOnce() -> (Vec<caps::EncoderInfo>, Vec<u64>) {
        let adapters = adapters.to_vec();
        move || {
            runs.set(runs.get() + 1);
            (vec![info(&format!("probe {}", runs.get()))], adapters)
        }
    }

    fn unseen(adapter: u64) -> impl FnOnce(&Probed) -> Option<&'static str> {
        move |p| (!p.adapters.contains(&adapter)).then_some("new_adapter")
    }

    #[test]
    fn the_probe_runs_once_and_again_only_when_stale() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        // Reused, whoever asks and for a GPU it saw.
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        assert_eq!(
            cache.get(false, unseen(7), prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        assert_eq!(runs.get(), 1);
        // A GPU the probe never saw (new, or its driver was reset) probes again.
        assert_eq!(
            cache.get(false, unseen(9), prober(&runs, &[9]))[0].adapter,
            "probe 2"
        );
        assert_eq!(
            cache.get(false, unseen(9), prober(&runs, &[9]))[0].adapter,
            "probe 2"
        );
        // So does a failed open.
        cache.forget(false, "open_failed");
        assert_eq!(
            cache.get(false, |_| None, prober(&runs, &[9]))[0].adapter,
            "probe 3"
        );
        assert_eq!(runs.get(), 3);
    }

    #[test]
    fn the_old_arm_probes_once_per_process_and_never_again() {
        let cache = EncoderCache::new();
        let runs = std::cell::Cell::new(0);
        assert_eq!(
            cache.get(true, unseen(9), prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        assert_eq!(
            cache.get(true, unseen(9), prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        cache.forget(true, "open_failed");
        assert_eq!(
            cache.get(true, |_| None, prober(&runs, &[7]))[0].adapter,
            "probe 1"
        );
        assert_eq!(runs.get(), 1);
    }
}
