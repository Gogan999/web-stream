//! The OS-specific pieces: input injection, game audio capture, the virtual mic and waking the
//! monitors; with [`use_synthetic_audio`], a beep for game audio and a level meter for the mic.

use tokio::sync::mpsc;
use ws_audio::{LoopbackConfig, MicConfig, MicReceiver};
use ws_input::DisplayRect;
use ws_input::cursor::CursorState;
use ws_proto::{AudioPacket, HostControl};

use crate::wake::DisplayState;

/// Synthetic game audio and mic, for test hosts.
#[cfg(not(windows))]
static SYNTHETIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// From now on game audio is a beep every second and the browser's mic plays into a level meter.
#[cfg(not(windows))]
pub fn use_synthetic_audio() {
    SYNTHETIC.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(windows))]
fn synthetic() -> bool {
    SYNTHETIC.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::sync::Once;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
    use windows::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, ES_DISPLAY_REQUIRED, POWERBROADCAST_SETTING,
        PowerSettingRegisterNotification, SetThreadExecutionState,
    };
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE};
    use ws_input::InputSink;

    pub type Sink = ws_input::WindowsInput;
    pub type Loopback = ws_audio::LoopbackCapture;
    pub type Mic = ws_audio::MicPlayback;

    /// The console display state; `u32::MAX` until Windows has said.
    static DISPLAY_STATE: AtomicU32 = AtomicU32::new(u32::MAX);

    /// Called by Windows, so it must not panic: nothing in it can.
    unsafe extern "system" fn power_setting(
        _context: *const c_void,
        kind: u32,
        setting: *const c_void,
    ) -> u32 {
        if kind != PBT_POWERSETTINGCHANGE || setting.is_null() {
            return 0;
        }
        let setting = setting.cast::<POWERBROADCAST_SETTING>();
        // SAFETY: for this event Windows passes a POWERBROADCAST_SETTING.
        let (guid, len) = unsafe { ((*setting).PowerSetting, (*setting).DataLength) };
        if guid == GUID_CONSOLE_DISPLAY_STATE && len as usize >= size_of::<u32>() {
            // SAFETY: `Data` starts `len` bytes of value, read without assuming alignment.
            let value =
                unsafe { std::ptr::read_unaligned((&raw const (*setting).Data).cast::<u32>()) };
            DISPLAY_STATE.store(value, Ordering::Relaxed);
        }
        0
    }

    /// Starts following the display state, once per process.
    pub fn watch_display_state() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // Never unregistered, so never freed.
            let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(power_setting),
                Context: std::ptr::null_mut(),
            }));
            let mut registration = std::ptr::null_mut();
            // SAFETY: `params` lives as long as the process and the other pointers for the call.
            let result = unsafe {
                PowerSettingRegisterNotification(
                    &GUID_CONSOLE_DISPLAY_STATE,
                    DEVICE_NOTIFY_CALLBACK,
                    HANDLE((&raw mut *params).cast()),
                    &mut registration,
                )
            };
            if result != ERROR_SUCCESS {
                tracing::warn!(
                    error = result.0,
                    "can't tell whether the monitors are on; waking them for every connection"
                );
            }
        });
    }

    /// `None` when unknown.
    pub fn display_state() -> Option<DisplayState> {
        match DISPLAY_STATE.load(Ordering::Relaxed) {
            0 => Some(DisplayState::Off),
            1 => Some(DisplayState::On),
            2 => Some(DisplayState::Dimmed),
            _ => None,
        }
    }

    /// Moves the pointer 1 px and back, which turns the monitors on.
    pub fn wake_displays() {
        // A thread of its own: following the input desktop (lock screen) moves the thread.
        let nudge = std::thread::Builder::new()
            .name("ws-wake".into())
            .spawn(|| {
                ws_desktop::follow_input_desktop();
                let mut input = ws_input::WindowsInput::new(|_| {});
                for dx in [1, -1] {
                    if let Err(e) = input.mouse_move(dx, 0) {
                        tracing::warn!("waking the monitors: {e}");
                    }
                }
                // SAFETY: no pointers. Without ES_CONTINUOUS it only resets the idle timer.
                unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED) };
            });
        match nudge {
            Ok(thread) => {
                if thread.join().is_err() {
                    tracing::warn!("waking the monitors panicked");
                }
            }
            Err(e) => tracing::warn!("waking the monitors: {e}"),
        }
    }

    pub fn input_sink(rumble: impl Fn(HostControl) + Send + Sync + 'static) -> Sink {
        ws_input::WindowsInput::new(rumble)
    }

    pub fn set_display_rect(sink: &mut Sink, rect: DisplayRect) {
        sink.set_display_rect(rect);
    }

    pub fn start_loopback(
        config: LoopbackConfig,
        packets: mpsc::Sender<AudioPacket>,
    ) -> ws_audio::Result<Loopback> {
        ws_audio::LoopbackCapture::start(config, packets)
    }

    pub fn start_mic(config: MicConfig) -> ws_audio::Result<(Mic, MicReceiver)> {
        ws_audio::MicPlayback::start(config)
    }

    /// Reads the host pointer; called from the cursor thread only.
    pub fn cursor_reader() -> Option<impl FnMut() -> Option<CursorState>> {
        let mut reader = ws_input::cursor::CursorReader::new();
        Some(move || reader.read())
    }

    pub fn audio_devices() -> ws_audio::Result<Vec<String>> {
        ws_audio::list_render_devices()
    }

    pub fn set_audio(capture: &Loopback, bitrate: u32, frame_ms: u32) {
        capture.set_bitrate(bitrate);
        capture.set_frame_ms(frame_ms);
    }

    pub fn set_display_mode(
        display: ws_proto::DisplayId,
        width: u32,
        height: u32,
    ) -> ws_capture::Result<ws_capture::ModeChange> {
        ws_capture::set_display_mode(display, width, height)
    }

    pub fn restore_display_mode(display: ws_proto::DisplayId) -> ws_capture::Result<()> {
        ws_capture::restore_display_mode(display)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use ws_audio::synthetic::{BeepSource, MicMeter};
    use ws_proto::lock::IgnorePoison;

    pub type Sink = ws_input::LinuxInput;

    pub enum Loopback {
        Device(ws_audio::LoopbackCapture),
        Synthetic(BeepSource),
    }

    pub enum Mic {
        Device(#[allow(dead_code)] ws_audio::MicPlayback),
        Synthetic(#[allow(dead_code)] MicMeter),
    }

    /// How long the box around all displays is trusted.
    const DESKTOP_TTL: Duration = Duration::from_secs(5);

    /// Monitors are only woken on Windows.
    pub fn watch_display_state() {}

    pub fn display_state() -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    pub fn wake_displays() {}

    pub fn input_sink(rumble: impl Fn(HostControl) + Send + Sync + 'static) -> Sink {
        crate::sas::install(ws_input::send_ctrl_alt_del);
        ws_input::LinuxInput::new(rumble)
    }

    pub fn set_display_rect(sink: &mut Sink, rect: DisplayRect) {
        sink.set_display_rect(rect, desktop_around(rect));
    }

    /// The box around every display and `rect`.
    fn desktop_around(rect: DisplayRect) -> DisplayRect {
        static CACHE: Mutex<Option<(Instant, DisplayRect)>> = Mutex::new(None);
        let mut cache = CACHE.lock().ignore_poison();
        if let Some((at, desktop)) = *cache {
            if at.elapsed() < DESKTOP_TTL && union(desktop, rect) == desktop {
                return desktop;
            }
        }
        let desktop = ws_capture::list_displays()
            .unwrap_or_default()
            .iter()
            .map(|d| DisplayRect {
                left: d.x,
                top: d.y,
                width: d.width as i32,
                height: d.height as i32,
            })
            .fold(rect, union);
        *cache = Some((Instant::now(), desktop));
        desktop
    }

    fn union(a: DisplayRect, b: DisplayRect) -> DisplayRect {
        let left = a.left.min(b.left);
        let top = a.top.min(b.top);
        let right = (a.left + a.width).max(b.left + b.width);
        let bottom = (a.top + a.height).max(b.top + b.height);
        DisplayRect {
            left,
            top,
            width: right - left,
            height: bottom - top,
        }
    }

    pub fn start_loopback(
        config: LoopbackConfig,
        packets: mpsc::Sender<AudioPacket>,
    ) -> ws_audio::Result<Loopback> {
        if super::synthetic() {
            return BeepSource::start(config, packets).map(Loopback::Synthetic);
        }
        ws_audio::LoopbackCapture::start(config, packets).map(Loopback::Device)
    }

    pub fn start_mic(config: MicConfig) -> ws_audio::Result<(Mic, MicReceiver)> {
        if super::synthetic() {
            let (meter, receiver) = MicMeter::start(config)?;
            return Ok((Mic::Synthetic(meter), receiver));
        }
        let (mic, receiver) = ws_audio::MicPlayback::start(config)?;
        Ok((Mic::Device(mic), receiver))
    }

    /// Reads the host pointer from the KMS cursor plane; called from the cursor thread only.
    pub fn cursor_reader() -> Option<impl FnMut() -> Option<CursorState>> {
        if !std::path::Path::new("/dev/dri").exists() {
            return None;
        }
        let mut reader = ws_input::cursor::KmsCursorReader::new();
        let mut displays: Option<(Instant, Vec<ws_proto::DisplayInfo>)> = None;
        Some(move || {
            if displays
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= DESKTOP_TTL)
            {
                displays = Some((
                    Instant::now(),
                    ws_capture::list_displays().unwrap_or_default(),
                ));
            }
            let list = displays.as_ref().map_or(&[][..], |(_, d)| d.as_slice());
            let c = reader.read(|connector| origin_of(list, connector))?;
            let (ox, oy) = origin_of(list, &c.connector);
            Some(CursorState {
                look: c.look,
                x: c.x.saturating_add(ox),
                y: c.y.saturating_add(oy),
            })
        })
    }

    /// Desktop position of the display on `connector`: the one named after it, else the only one.
    fn origin_of(displays: &[ws_proto::DisplayInfo], connector: &str) -> (i32, i32) {
        let named = (!connector.is_empty())
            .then(|| {
                displays.iter().find(|d| {
                    d.name == connector
                        || d.name.ends_with(&format!("-{connector}"))
                        || d.name.contains(&format!("({connector})"))
                })
            })
            .flatten();
        match (named, displays) {
            (Some(d), _) | (None, [d]) => (d.x, d.y),
            _ => (0, 0),
        }
    }

    pub fn audio_devices() -> ws_audio::Result<Vec<String>> {
        if super::synthetic() {
            return Ok(vec!["Synthetic beep".into()]);
        }
        ws_audio::list_render_devices()
    }

    pub fn set_audio(capture: &Loopback, bitrate: u32, frame_ms: u32) {
        match capture {
            Loopback::Device(c) => {
                c.set_bitrate(bitrate);
                c.set_frame_ms(frame_ms);
            }
            Loopback::Synthetic(c) => {
                c.set_bitrate(bitrate);
                c.set_frame_ms(frame_ms);
            }
        }
    }

    /// Through the signed-in user's session (see `display_mode`).
    pub fn set_display_mode(
        display: ws_proto::DisplayId,
        width: u32,
        height: u32,
    ) -> ws_capture::Result<ws_capture::ModeChange> {
        crate::display_mode::set_display_mode(display, width, height)
    }

    pub fn restore_display_mode(display: ws_proto::DisplayId) -> ws_capture::Result<()> {
        crate::display_mode::restore_display_mode(display)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const fn rect(left: i32, top: i32, width: i32, height: i32) -> DisplayRect {
            DisplayRect {
                left,
                top,
                width,
                height,
            }
        }

        #[test]
        fn union_spans_side_by_side_and_stacked_displays() {
            let a = rect(0, 0, 1920, 1080);
            let b = rect(-2560, 0, 2560, 1440);
            assert_eq!(union(a, b), rect(-2560, 0, 4480, 1440));
            let c = rect(0, -1080, 1920, 1080);
            assert_eq!(union(a, c), rect(0, -1080, 1920, 2160));
            assert_eq!(union(a, a), a);
        }

        fn display(name: &str, x: i32) -> ws_proto::DisplayInfo {
            ws_proto::DisplayInfo {
                id: ws_proto::DisplayId(0),
                name: name.into(),
                x,
                y: 0,
                width: 1920,
                height: 1080,
                refresh_mhz: 0,
                primary: false,
            }
        }

        #[test]
        fn cursor_origin_follows_the_connector_name() {
            let two = [display("DP-1", 0), display("card1-HDMI-A-1", 1920)];
            assert_eq!(origin_of(&two, "HDMI-A-1"), (1920, 0));
            assert_eq!(origin_of(&two, "DP-1"), (0, 0));
            assert_eq!(origin_of(&two, "DP-2"), (0, 0));
            assert_eq!(
                origin_of(&[display("Dell (DP-3)", 2560)], "DP-3"),
                (2560, 0)
            );
            assert_eq!(origin_of(&[display("screen", 100)], ""), (100, 0));
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::*;
    use ws_input::{GamepadKind, InputSink, SinkError, keymap::KeyTarget};
    use ws_proto::{GamepadState, MouseButton};

    /// Logs what would have been injected.
    pub struct Sink;

    impl InputSink for Sink {
        fn text(&mut self, text: &str) -> Result<(), SinkError> {
            tracing::debug!(chars = text.chars().count(), "input: text");
            Ok(())
        }
        fn key(&mut self, key: KeyTarget, down: bool) -> Result<(), SinkError> {
            tracing::debug!(?key, down, "input: key");
            Ok(())
        }
        fn mouse_move(&mut self, dx: i32, dy: i32) -> Result<(), SinkError> {
            tracing::trace!(dx, dy, "input: mouse move");
            Ok(())
        }
        fn mouse_move_abs(&mut self, x: u16, y: u16) -> Result<(), SinkError> {
            tracing::trace!(x, y, "input: mouse abs");
            Ok(())
        }
        fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<(), SinkError> {
            tracing::debug!(?button, down, "input: mouse button");
            Ok(())
        }
        fn mouse_wheel(&mut self, dx: i32, dy: i32) -> Result<(), SinkError> {
            tracing::debug!(dx, dy, "input: wheel");
            Ok(())
        }
        fn gamepad_connect(&mut self, index: u8, kind: GamepadKind) -> Result<(), SinkError> {
            tracing::debug!(index, ?kind, "input: gamepad connect");
            Ok(())
        }
        fn gamepad_update(&mut self, index: u8, _: &GamepadState) -> Result<(), SinkError> {
            tracing::trace!(index, "input: gamepad state");
            Ok(())
        }
        fn gamepad_disconnect(&mut self, index: u8) -> Result<(), SinkError> {
            tracing::debug!(index, "input: gamepad disconnect");
            Ok(())
        }
    }

    use super::synthetic;
    use ws_audio::synthetic::{BeepSource, MicMeter};

    pub struct Loopback(BeepSource);
    pub struct Mic(#[allow(dead_code)] MicMeter);

    /// Monitors are only woken on Windows.
    pub fn watch_display_state() {}

    pub fn display_state() -> Option<DisplayState> {
        Some(DisplayState::On)
    }

    pub fn wake_displays() {}

    pub fn input_sink(_rumble: impl Fn(HostControl) + Send + Sync + 'static) -> Sink {
        Sink
    }

    pub fn set_display_rect(_: &mut Sink, _: DisplayRect) {}

    pub fn start_loopback(
        config: LoopbackConfig,
        packets: mpsc::Sender<AudioPacket>,
    ) -> ws_audio::Result<Loopback> {
        if !synthetic() {
            return Err(unsupported());
        }
        Ok(Loopback(BeepSource::start(config, packets)?))
    }

    pub fn start_mic(config: MicConfig) -> ws_audio::Result<(Mic, MicReceiver)> {
        if !synthetic() {
            return Err(unsupported());
        }
        let (meter, receiver) = MicMeter::start(config)?;
        Ok((Mic(meter), receiver))
    }

    pub fn cursor_reader() -> Option<impl FnMut() -> Option<CursorState>> {
        None::<fn() -> Option<CursorState>>
    }

    pub fn audio_devices() -> ws_audio::Result<Vec<String>> {
        if synthetic() {
            return Ok(vec!["Synthetic beep".into()]);
        }
        Err(unsupported())
    }

    pub fn set_audio(capture: &Loopback, bitrate: u32, frame_ms: u32) {
        capture.0.set_bitrate(bitrate);
        capture.0.set_frame_ms(frame_ms);
    }

    pub fn set_display_mode(
        display: ws_proto::DisplayId,
        width: u32,
        height: u32,
    ) -> ws_capture::Result<ws_capture::ModeChange> {
        ws_capture::set_display_mode(display, width, height)
    }

    pub fn restore_display_mode(display: ws_proto::DisplayId) -> ws_capture::Result<()> {
        ws_capture::restore_display_mode(display)
    }

    fn unsupported() -> ws_audio::AudioError {
        ws_audio::AudioError::Platform("audio is only supported on Windows".into())
    }
}

pub use imp::*;
