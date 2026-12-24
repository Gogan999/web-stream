//! WASAPI loopback capture of an output device, encoded to Opus.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient,
    IAudioClient, IMMDevice, WAVEFORMATEX,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::WaitForSingleObject;
use ws_proto::{AudioPacket, MicrosMono, mono_now};

use super::{
    AudioThread, Event, activate, device_id, find_render_device, friendly_name, is_mic_cable,
    mix_format, native_format,
};
use crate::convert::{Converter, InputFormat, SAMPLE_RATE, SampleFormat};
use crate::encode::{FRAME_DURATION, FRAME_SAMPLES, OpusFrameEncoder};
use crate::{AudioError, LoopbackConfig, Result};

/// 20 ms of engine buffer.
const BUFFER_HNS: i64 = 200_000;
/// Silence is sent after this long without packets.
const SILENCE_AFTER: Duration = Duration::from_millis(30);
/// At most 100 ms of silence per fill.
const MAX_SILENCE_FRAMES: usize = 10;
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

/// Asks the engine to convert to 48 kHz stereo float; falls back to the mix format.
fn init_client(device: &IMMDevice) -> Result<(IAudioClient, InputFormat)> {
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let native = native_format();
    let client = activate(device)?;
    // SAFETY: the format pointer is valid for the call.
    let converted = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &native.Format,
            None,
        )
    };
    if converted.is_ok() {
        let f = InputFormat {
            format: SampleFormat::F32,
            channels: 2,
            rate: SAMPLE_RATE,
        };
        return Ok((client, f));
    }
    let client = activate(device)?;
    let (input, raw) = mix_format(&client)?;
    // At info, so that logs show how often the fallback is in use (GOAL-50 D5). The converter says
    // whether it also has to resample.
    info!(
        ?input,
        error = ?converted.err(),
        "Windows does not convert this output to 48 kHz stereo; capturing its own format"
    );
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

/// When a capture buffer's first frame was at the device, from the QPC time WASAPI gives with it
/// (in 100 ns units), on the clock of the diagnostic log. `None` if the clock can't be read.
fn device_time(qpc: u64) -> Option<MicrosMono> {
    let (mut count, mut frequency) = (0i64, 0i64);
    // SAFETY: both pointers are valid for the calls.
    unsafe {
        QueryPerformanceCounter(&mut count).ok()?;
        QueryPerformanceFrequency(&mut frequency).ok()?;
    }
    if frequency <= 0 {
        return None;
    }
    let now = i128::from(count) * 10_000_000 / i128::from(frequency);
    // Signed: nothing promises that the device's time is not a little ahead of ours.
    let age_us = (now - i128::from(qpc)) / 10;
    u64::try_from(i128::from(mono_now()) - age_us).ok()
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
    let mut audio_end = Instant::now();
    let mut last_default_check = Instant::now();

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
            let (frames, flags, qpc, buffer) = unsafe {
                let next = match stream.capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Ok(End::Reopen),
                    Err(e) => return Err(e.into()),
                };
                if next == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                let mut qpc = 0u64;
                stream
                    .capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                // A null buffer with frames > 0 is treated as silence.
                let bytes: &[u8] = if data.is_null() {
                    flags |= AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
                    &[]
                } else {
                    std::slice::from_raw_parts(data, frames as usize * frame_bytes)
                };
                (frames, flags, qpc, bytes)
            };
            samples.clear();
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                stream.converter.push_silence(frames as usize, &mut samples);
            } else {
                stream.converter.push(buffer, &mut samples);
            }
            // SAFETY: releases exactly what GetBuffer returned.
            unsafe { stream.capture.ReleaseBuffer(frames)? };
            let now = Instant::now();
            let captured_at = now
                .checked_sub(Duration::from_secs_f64(frames as f64 / rate) + filter_delay)
                .unwrap_or(now);
            // Only for the `audio_latency` diagnostic line.
            let timed = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0 && qpc != 0;
            let device = if timed && ws_diag::enabled() {
                device_time(qpc).map(|t| t.saturating_sub(filter_delay.as_micros() as u64))
            } else {
                None
            };
            encoder.push_stamped(&samples, captured_at, device, |packet, device| {
                if let Some(device) = device {
                    ws_diag::audio_latency::captured(packet.capture_time, device);
                }
                send(packet);
            })?;
            audio_end = now;
            got_data = true;
        }

        let now = Instant::now();
        if !got_data && now.duration_since(audio_end) >= SILENCE_AFTER {
            let gap = now.duration_since(audio_end) - FRAME_DURATION;
            let frames = (gap.as_micros() / FRAME_DURATION.as_micros()) as usize;
            let capped = frames.min(MAX_SILENCE_FRAMES);
            if capped > 0 {
                samples.clear();
                // Through the converter, so that a resampler gives out the end of the sound before
                // the gap now, not in front of whatever plays next.
                stream
                    .converter
                    .push_gap(capped * FRAME_SAMPLES, &mut samples);
                let captured_at = audio_end.checked_sub(filter_delay).unwrap_or(audio_end);
                encoder.push(&samples, captured_at, &mut *send)?;
                audio_end = if capped < frames {
                    now
                } else {
                    audio_end + FRAME_DURATION * capped as u32
                };
            }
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
