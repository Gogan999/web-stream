//! WASAPI loopback capture of an output device, encoded to Opus.
//!
//! Diagnostic switch: `WS_G50_AUTOCONVERT=off`, read once per process and only while diagnostics are
//! on, captures the device's own format without asking Windows to convert it first. Otherwise our
//! resampler only runs where Windows refuses, which a test cannot bring about. The device has to be
//! set to another rate than 48 kHz, or there is still nothing to resample.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock, mpsc as std_mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDevice,
    WAVEFORMATEX,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use ws_proto::AudioPacket;

use super::{
    AudioThread, Event, activate, device_id, find_render_device, friendly_name, is_mic_cable,
    mix_format, native_format,
};
use crate::convert::{Converter, InputFormat, SAMPLE_RATE, SampleFormat};
use crate::encode::OpusFrameEncoder;
use crate::pace::Pace;
use crate::{AudioError, LoopbackConfig, Result};

/// 100 ms of engine buffer. Windows delivers several periods at once when an idle device wakes, and
/// loses what does not fit. Packets are read as they arrive, so the size adds no delay.
const BUFFER_HNS: i64 = 1_000_000;
const DEFAULT_DEVICE_CHECK: Duration = Duration::from_secs(1);

/// Captures what the host is playing and sends it as 10 or 20 ms Opus packets.
pub struct LoopbackCapture {
    stop: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    frame_ms: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackCapture {
    /// Opens the device and starts capturing.
    pub fn start(config: LoopbackConfig, packets: mpsc::Sender<AudioPacket>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let bitrate = Arc::new(AtomicU32::new(config.bitrate));
        let frame_ms = Arc::new(AtomicU32::new(config.frame_ms));
        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        let thread = {
            let tuning = Tuning {
                bitrate: bitrate.clone(),
                frame_ms: frame_ms.clone(),
            };
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("ws-audio-loopback".into())
                .spawn(move || run(config, packets, stop, tuning, ready_tx))
                .map_err(|e| AudioError::Platform(e.to_string()))?
        };
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                bitrate,
                frame_ms,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(AudioError::Platform(
                "loopback thread exited during start".into(),
            )),
        }
    }

    /// Changes the Opus bitrate from the next packet on.
    pub fn set_bitrate(&self, bits_per_second: u32) {
        self.bitrate.store(bits_per_second, Ordering::Relaxed);
    }

    /// Changes the Opus frame length (one of [`crate::FRAME_MS`]) from the next frame on.
    pub fn set_frame_ms(&self, ms: u32) {
        self.frame_ms.store(ms, Ordering::Relaxed);
    }
}

/// Encoder settings the capture thread picks up while it runs.
struct Tuning {
    bitrate: Arc<AtomicU32>,
    frame_ms: Arc<AtomicU32>,
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
    converter: Converter,
    device_id: String,
}

impl Stream {
    fn open(device: &IMMDevice) -> Result<Self> {
        let name = friendly_name(device).unwrap_or_default();
        if is_mic_cable(&name) {
            warn!(
                device = name,
                "game audio is captured from a virtual mic cable, so the browser will hear its own \
                 mic; make your speakers or headphones the default output"
            );
        }
        let event = Event::new()?;
        let (client, input) = init_client(device)?;
        // SAFETY: COM calls on an initialised client.
        let capture = unsafe {
            let _ = client.SetEventHandle(event.0);
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            capture
        };
        info!(?input, "loopback capture started");
        Ok(Self {
            client,
            capture,
            event,
            converter: Converter::new(input),
            device_id: device_id(device)?,
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: COM call on a valid client.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Whether `WS_G50_AUTOCONVERT=off` asks for the device's own format (see the module docs). Read
/// once.
fn autoconvert_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| {
        let off = off_from_switch(ws_diag::enabled(), || {
            std::env::var("WS_G50_AUTOCONVERT").ok()
        });
        ws_diag::diag!("g50_switch", "name=WS_G50_AUTOCONVERT off={off}");
        off
    })
}

/// Windows converts unless the switch says `off`, which is not even looked at without diagnostics.
fn off_from_switch(diagnostics: bool, value: impl FnOnce() -> Option<String>) -> bool {
    diagnostics && value().is_some_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

/// Asks the engine to convert to 48 kHz stereo float; falls back to the mix format.
fn init_client(device: &IMMDevice) -> Result<(IAudioClient, InputFormat)> {
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    // Why Windows refused, or `None` if it was not asked.
    let refused = if autoconvert_off() {
        None
    } else {
        let native = native_format();
        let client = activate(device)?;
        // SAFETY: the format pointer is valid for the call.
        let converted = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &native.Format,
                None,
            )
        };
        match converted {
            Ok(()) => {
                let f = InputFormat {
                    format: SampleFormat::F32,
                    channels: 2,
                    rate: SAMPLE_RATE,
                };
                return Ok((client, f));
            }
            Err(e) => Some(e),
        }
    };
    let client = activate(device)?;
    let (input, raw) = mix_format(&client)?;
    // At info, so that logs show how often the fallback is in use (GOAL-50 D5). The converter says
    // whether it also has to resample.
    match refused {
        Some(error) => info!(
            ?input,
            ?error,
            "Windows does not convert this output to 48 kHz stereo; capturing its own format"
        ),
        None => info!(
            ?input,
            "WS_G50_AUTOCONVERT=off: capturing this output's own format"
        ),
    }
    // SAFETY: `raw` holds the device's own mix format.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_HNS,
            0,
            raw.as_ptr() as *const WAVEFORMATEX,
            None,
        )?;
    }
    Ok((client, input))
}

enum End {
    Stopped,
    /// The device was removed, disabled, or is no longer the default.
    Reopen,
}

fn run(
    config: LoopbackConfig,
    packets: mpsc::Sender<AudioPacket>,
    stop: Arc<AtomicBool>,
    tuning: Tuning,
    ready: std_mpsc::SyncSender<Result<()>>,
) {
    let setup = AudioThread::enter().and_then(|t| {
        let mut encoder = OpusFrameEncoder::new(tuning.bitrate.load(Ordering::Relaxed))?;
        encoder.set_frame_ms(tuning.frame_ms.load(Ordering::Relaxed))?;
        encoder.follow_redundancy(config.redundant.clone());
        Ok((t, encoder))
    });
    let (_thread, mut encoder) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut ready = Some(ready);
    let mut dropped = 0u64;
    let mut send = |p: AudioPacket| {
        if packets.try_send(p).is_err() {
            dropped += 1;
            if dropped.is_power_of_two() {
                debug!(dropped, "audio packet dropped, consumer is behind or gone");
            }
        }
    };
    while !stop.load(Ordering::Relaxed) {
        let stream = find_render_device(config.device.as_deref()).and_then(|d| Stream::open(&d));
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                if let Some(r) = ready.take() {
                    let _ = r.send(Err(e));
                    return;
                }
                warn!("loopback device unavailable, retrying: {e}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        if let Some(r) = ready.take() {
            let _ = r.send(Ok(()));
        }
        match capture(stream, &config, &mut encoder, &stop, &tuning, &mut send) {
            Ok(End::Stopped) => break,
            Ok(End::Reopen) => info!("audio output changed, reopening loopback"),
            Err(e) => {
                warn!("loopback capture failed, reopening: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn capture(
    mut stream: Stream,
    config: &LoopbackConfig,
    encoder: &mut OpusFrameEncoder,
    stop: &AtomicBool,
    tuning: &Tuning,
    send: &mut impl FnMut(AudioPacket),
) -> Result<End> {
    let frame_bytes = stream.converter.input().frame_bytes();
    let rate = stream.converter.input().rate as f64;
    // What the converter gives out was captured this much earlier than what went in with it.
    let filter_delay = stream.converter.delay();
    let mut samples = Vec::with_capacity(SAMPLE_RATE as usize / 50 * 2);
    let mut current_bitrate = tuning.bitrate.load(Ordering::Relaxed);
    let mut current_frame_ms = tuning.frame_ms.load(Ordering::Relaxed);
    let mut pace = Pace::new(Instant::now());
    let mut last_default_check = Instant::now();
    let mut first_buffer = true;
    let mut discontinuities = 0u64;

    while !stop.load(Ordering::Relaxed) {
        // SAFETY: valid event handle owned by `stream`.
        unsafe { WaitForSingleObject(stream.event.0, 5) };

        let wanted = tuning.bitrate.load(Ordering::Relaxed);
        if wanted != current_bitrate {
            encoder.set_bitrate(wanted)?;
            current_bitrate = wanted;
        }
        let wanted = tuning.frame_ms.load(Ordering::Relaxed);
        if wanted != current_frame_ms {
            encoder.set_frame_ms(wanted)?;
            current_frame_ms = wanted;
        }

        let mut got_data = false;
        loop {
            // SAFETY: COM calls on a started capture client; the buffer is valid for `frames *
            // frame_bytes` bytes until ReleaseBuffer.
            let (now, queued, frames, flags, buffer) = unsafe {
                let next = match stream.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Ok(End::Reopen),
                    Err(e) => return Err(e.into()),
                };
                if next == 0 {
                    break;
                }
                // Everything still waiting, this packet included. Not the packet's own time from
                // Windows: that is when it will be heard, some 20 to 40 ms from now.
                let queued = match stream.client.GetCurrentPadding() {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Ok(End::Reopen),
                    Err(e) => return Err(e.into()),
                };
                let now = Instant::now();
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                stream
                    .capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                // A null buffer with frames > 0 is treated as silence.
                let bytes: &[u8] = if data.is_null() {
                    flags |= AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
                    &[]
                } else {
                    std::slice::from_raw_parts(data, frames as usize * frame_bytes)
                };
                (now, queued.max(frames), frames, flags, bytes)
            };
            // Windows sets it on a stream's first buffer too, where it means nothing.
            if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 && !first_buffer {
                discontinuities += 1;
                if discontinuities.is_power_of_two() {
                    debug!(discontinuities, "captured audio has a gap");
                }
            }
            first_buffer = false;
            samples.clear();
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                stream.converter.push_silence(frames as usize, &mut samples);
            } else {
                stream.converter.push(buffer, &mut samples);
            }
            // SAFETY: releases exactly what GetBuffer returned.
            unsafe { stream.capture.ReleaseBuffer(frames)? };
            let captured_at = now
                .checked_sub(Duration::from_secs_f64(queued as f64 / rate) + filter_delay)
                .unwrap_or(now);
            pace.push(encoder, &samples, captured_at, now, send)?;
            got_data = true;
        }

        let now = Instant::now();
        if !got_data {
            pace.idle(encoder, now, |tail| stream.converter.flush(tail), send)?;
        }

        if config.device.is_none() && now.duration_since(last_default_check) >= DEFAULT_DEVICE_CHECK
        {
            last_default_check = now;
            if let Ok(id) = find_render_device(None).and_then(|d| device_id(&d)) {
                if id != stream.device_id {
                    return Ok(End::Reopen);
                }
            }
        }
    }
    Ok(End::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_off_and_only_with_diagnostics_captures_the_devices_own_format() {
        let off = |diagnostics, value: Option<&str>| {
            off_from_switch(diagnostics, || value.map(String::from))
        };
        assert!(off(true, Some("off")));
        assert!(off(true, Some(" Off")));
        for value in [None, Some(""), Some("on"), Some("old"), Some("0")] {
            assert!(!off(true, value), "{value:?}");
        }
        assert!(!off(false, Some("off")));
        assert!(!off_from_switch(false, || panic!("it was read")));
    }
}
