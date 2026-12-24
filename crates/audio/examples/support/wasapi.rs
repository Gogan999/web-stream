//! The WASAPI side of the examples that play into a virtual output device, `loopback-check` and the
//! host's `split-audio`: what devices there are and who uses them, a guard so that nothing is ever
//! heard, a player, and a recorder that keeps what the host's capture ignores (flags, positions,
//! timing).

// Each example uses a part of it.
#![allow(dead_code)]

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AudioSessionStateActive, DEVICE_STATE_ACTIVE,
    EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClock, IAudioRenderClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture,
    eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::core::{HSTRING, Interface, PWSTR, w};

type Result<T> = windows::core::Result<T>;
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Outputs with no speakers behind them.
const VIRTUAL: [&str; 3] = ["Steam Streaming Speakers", "CABLE Input", "CABLE In 16ch"];
/// Not a whole second, so it cannot be mistaken for the capture's query of the default device.
const GUARD_EVERY: Duration = Duration::from_millis(700);
/// Digital silence of 100 ms, in frames: far longer than any signal rests at zero.
const PAUSE: usize = 4_800;

/// COM, 1 ms timers and the scheduling class the host's capture thread runs in.
pub struct AudioThread(Option<HANDLE>);

impl AudioThread {
    pub fn enter() -> Result<Self> {
        // SAFETY: no pointers; undone in Drop on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        // SAFETY: no pointers; undone in Drop.
        unsafe { timeBeginPeriod(1) };
        let mut task = 0;
        // SAFETY: `task` outlives the call.
        Ok(Self(unsafe {
            AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task).ok()
        }))
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        if let Some(h) = self.0 {
            // SAFETY: the handle came from `enter` on this thread.
            let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
        }
        // SAFETY: matches timeBeginPeriod in `enter`.
        unsafe { timeEndPeriod(1) };
        // SAFETY: matches CoInitializeEx in `enter`.
        unsafe { CoUninitialize() };
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: every caller holds an AudioThread, so COM is initialised.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn take_string(p: PWSTR) -> String {
    // SAFETY: `p` is a terminated string from a COM call that hands over ownership.
    let s = unsafe { p.to_string() }.unwrap_or_default();
    // SAFETY: COM allocated it with CoTaskMemAlloc, and it is not used again.
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn device_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: COM call on a valid device.
    Ok(take_string(unsafe { device.GetId()? }))
}

fn default_id(flow: EDataFlow, role: windows::Win32::Media::Audio::ERole) -> Result<String> {
    // SAFETY: COM call on a valid enumerator.
    device_id(&unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, role)? })
}

fn friendly_name(device: &IMMDevice) -> Result<String> {
    // SAFETY: COM call on a valid device.
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    // SAFETY: COM call on a valid store.
    let value = unsafe { store.GetValue(&PKEY_Device_FriendlyName)? };
    // SAFETY: `value` is a valid PROPVARIANT; the copy is ours to free.
    Ok(take_string(unsafe { PropVariantToStringAlloc(&value)? }))
}

fn open(id: &str) -> Result<IMMDevice> {
    // SAFETY: the string outlives the call.
    unsafe { enumerator()?.GetDevice(&HSTRING::from(id)) }
}

fn activate<T: Interface>(device: &IMMDevice) -> Result<T> {
    // SAFETY: COM call on a valid device.
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

pub struct Device {
    pub id: String,
    pub name: String,
    pub capture: bool,
    pub default_for: Vec<&'static str>,
    /// Processes with a running stream on it, without this one.
    pub users: Vec<u32>,
    pub mix: String,
}

fn users(device: &IMMDevice) -> Result<Vec<u32>> {
    let manager: IAudioSessionManager2 = activate(device)?;
    // SAFETY: COM call on a valid manager.
    let sessions = unsafe { manager.GetSessionEnumerator()? };
    // SAFETY: COM call on a valid enumerator.
    let count = unsafe { sessions.GetCount()? };
    let mut out = vec![];
    for i in 0..count {
        // SAFETY: `i` is below the count.
        let session: IAudioSessionControl2 = unsafe { sessions.GetSession(i)? }.cast()?;
        // SAFETY: COM call on a valid session.
        let active = unsafe { session.GetState()? } == AudioSessionStateActive;
        // SAFETY: COM call on a valid session. It fails for a session several processes share.
        let pid = unsafe { session.GetProcessId() }.unwrap_or(0);
        if active && pid != std::process::id() {
            out.push(pid);
        }
    }
    Ok(out)
}

fn mix_format(client: &IAudioClient) -> Result<(u32, u16, u16)> {
    // SAFETY: COM call on a valid client; the format is freed below.
    let p = unsafe { client.GetMixFormat()? };
    // SAFETY: `p` points at a WAVEFORMATEX, which has no alignment above 1.
    let f = unsafe { p.read_unaligned() };
    // SAFETY: COM allocated it, and it is not used again.
    unsafe { CoTaskMemFree(Some(p as *const _)) };
    Ok((f.nSamplesPerSec, f.nChannels, f.wBitsPerSample))
}

pub fn devices() -> Result<Vec<Device>> {
    let mut out = vec![];
    for flow in [eRender, eCapture] {
        let defaults: Vec<(&str, String)> = [
            ("console", eConsole),
            ("multimedia", eMultimedia),
            ("communications", eCommunications),
        ]
        .into_iter()
        .filter_map(|(name, role)| Some((name, default_id(flow, role).ok()?)))
        .collect();
        // SAFETY: COM call on a valid enumerator.
        let all = unsafe { enumerator()?.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
        // SAFETY: COM call on a valid collection.
        for i in 0..unsafe { all.GetCount()? } {
            // SAFETY: `i` is below the count.
            let device = unsafe { all.Item(i)? };
            let id = device_id(&device)?;
            let mix = activate(&device).and_then(|c| mix_format(&c));
            out.push(Device {
                name: friendly_name(&device)?,
                capture: flow == eCapture,
                default_for: defaults
                    .iter()
                    .filter(|(_, d)| *d == id)
                    .map(|(n, _)| *n)
                    .collect(),
                users: users(&device)?,
                mix: mix.map_or_else(
                    |e| e.to_string(),
                    |(rate, channels, bits)| format!("{rate} Hz, {channels} ch, {bits} bit"),
                ),
                id,
            });
        }
    }
    Ok(out)
}

/// The device to play into, or why playing there could be heard or disturb something.
pub fn quiet_device(name: &str) -> std::result::Result<Device, Error> {
    let mut devices = devices()?;
    if name.contains("CABLE") {
        let heard = devices
            .iter()
            .find(|d| d.capture && d.name.contains("VB-Audio") && !d.users.is_empty());
        if let Some(d) = heard {
            return Err(format!("{:?} is recorded by pids {:?}", d.name, d.users).into());
        }
    }
    // The capture takes the first name that contains the one asked for.
    let at = devices
        .iter()
        .position(|d| !d.capture && d.name.to_lowercase().contains(&name.to_lowercase()))
        .ok_or("no such output device")?;
    let device = devices.swap_remove(at);
    if device.name != name {
        return Err(format!("give the whole name, {:?}", device.name).into());
    }
    if !VIRTUAL.iter().any(|v| name.contains(v)) {
        return Err("not known to be a virtual device, so it could be heard".into());
    }
    if !device.default_for.is_empty() {
        return Err("it is a default device, so other programs play there".into());
    }
    if !device.users.is_empty() {
        return Err(format!("pids {:?} are playing into it", device.users).into());
    }
    Ok(device)
}

/// [`quiet_device`], once 2 s of it were silent too.
pub fn silent_device(name: &str) -> std::result::Result<Device, Error> {
    let device = quiet_device(name)?;
    let before = record_for(&device.id, Duration::from_secs(2))?;
    if before.peak > 0.0 {
        return Err(format!("something plays there already (peak {})", before.peak).into());
    }
    Ok(device)
}

/// Checks [`quiet_device`] over and over until `done`. Once it fails this sets `stop`, for whoever
/// plays there, and returns why.
pub fn guard(
    name: &str,
    stop: &AtomicBool,
    done: impl Fn() -> bool,
) -> std::result::Result<(), Error> {
    let mut guarded = Instant::now();
    while !done() {
        std::thread::sleep(Duration::from_millis(20));
        if guarded.elapsed() >= GUARD_EVERY {
            guarded = Instant::now();
            if let Err(e) = quiet_device(name) {
                stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// The stretches of sound in `samples`, interleaved stereo, between pauses of digital silence. In
/// frames.
pub fn sounds(samples: &[f32]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = vec![];
    for (i, frame) in samples.chunks_exact(2).enumerate() {
        if frame.iter().all(|s| *s == 0.0) {
            continue;
        }
        match out.last_mut() {
            Some(last) if i - last.end < PAUSE => last.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// 48 kHz stereo float, as the host's capture asks for.
fn format() -> WAVEFORMATEXTENSIBLE {
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0x3,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

fn client(device_id: &str, flags: u32, buffer: Duration) -> Result<IAudioClient> {
    let client: IAudioClient = activate(&open(device_id)?)?;
    let format = format();
    let flags =
        flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let hns = (buffer.as_micros() * 10) as i64;
    // SAFETY: the format outlives the call.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            hns,
            0,
            &format.Format,
            None,
        )?
    };
    Ok(client)
}

#[link(name = "kernel32")]
unsafe extern "system" {
    // Declared here so the example does not need another feature of the `windows` crate.
    safe fn QueryPerformanceCounter(ticks: &mut i64) -> i32;
    safe fn QueryPerformanceFrequency(ticks: &mut i64) -> i32;
}

/// Now, on the clock WASAPI stamps positions with, in seconds.
pub fn qpc_seconds() -> f64 {
    let (mut ticks, mut frequency) = (0, 1);
    QueryPerformanceCounter(&mut ticks);
    QueryPerformanceFrequency(&mut frequency);
    ticks as f64 / frequency as f64
}

pub struct Played {
    pub start: Instant,
    pub samples: usize,
    /// How many seconds of it the device had played, and when on the clock of [`qpc_seconds`].
    pub positions: Vec<(f64, f64)>,
    /// Times the player itself ran dry, so its own gaps are not blamed on the capture.
    pub underruns: Vec<Instant>,
}

/// Plays `total` samples per channel of `signal`, or until `stop`, then stops its stream. The long
/// buffer rides out CPU load.
pub fn play(
    device_id: &str,
    total: usize,
    signal: impl Fn(usize) -> [f32; 2],
    stop: &AtomicBool,
) -> Result<Played> {
    let _thread = AudioThread::enter()?;
    let client = client(device_id, 0, Duration::from_millis(500))?;
    // SAFETY: COM call on an initialised client.
    let render: IAudioRenderClient = unsafe { client.GetService()? };
    // SAFETY: COM call on an initialised client.
    let size = unsafe { client.GetBufferSize()? } as usize;
    // SAFETY: COM call on an initialised client.
    let clock: IAudioClock = unsafe { client.GetService()? };
    // SAFETY: COM call on a valid clock.
    let frequency = unsafe { clock.GetFrequency()? } as f64;
    let mut out = Played {
        start: Instant::now(),
        samples: 0,
        positions: vec![],
        underruns: vec![],
    };
    let mut started = false;
    let queued = loop {
        // SAFETY: COM call on an initialised client.
        let queued = unsafe { client.GetCurrentPadding()? } as usize;
        if stop.load(Ordering::Relaxed) || (out.samples == total && queued == 0) {
            break queued;
        }
        if started && queued == 0 {
            out.underruns.push(Instant::now());
        }
        let frames = (size - queued).min(total - out.samples);
        if frames > 0 {
            // SAFETY: `frames` fits in the free part of the buffer.
            let data = unsafe { render.GetBuffer(frames as u32)? } as *mut f32;
            // SAFETY: GetBuffer returned room for `frames` stereo float frames, ours until
            // ReleaseBuffer.
            let data = unsafe { std::slice::from_raw_parts_mut(data, frames * 2) };
            for (i, frame) in data.chunks_exact_mut(2).enumerate() {
                frame.copy_from_slice(&signal(out.samples + i));
            }
            // SAFETY: releases what GetBuffer returned.
            unsafe { render.ReleaseBuffer(frames as u32, 0)? };
            out.samples += frames;
        }
        if !started {
            // SAFETY: COM call on an initialised client.
            unsafe { client.Start()? };
            started = true;
        }
        let (mut position, mut qpc) = (0, 0);
        // SAFETY: both pointers are to locals that outlive the call.
        unsafe { clock.GetPosition(&mut position, Some(&mut qpc))? };
        if position > 0 {
            out.positions
                .push((position as f64 / frequency, qpc as f64 / 1e7));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // SAFETY: COM call on an initialised client.
    unsafe { client.Stop()? };
    out.samples -= queued;
    Ok(out)
}

pub struct Buffer {
    pub at: Instant,
    /// Index of its first sample in [`Recording::left`].
    pub first: usize,
    pub frames: u32,
    pub flags: u32,
    pub device_position: u64,
    /// Capture time in 100 ns units.
    pub qpc: u64,
    /// GetCurrentPadding before it was read.
    pub queued: u32,
}

#[derive(Default)]
pub struct Recording {
    pub left: Vec<f32>,
    pub peak: f32,
    pub over: usize,
    pub buffers: Vec<Buffer>,
    pub buffer_size: u32,
    /// The longest time between two looks at the buffer.
    pub longest_wait: Duration,
    /// When the default device was asked for, and how long that took.
    pub queries: Vec<(Instant, Duration)>,
}

impl Recording {
    /// When the buffer with sample `index` was read.
    pub fn arrival(&self, index: usize) -> Instant {
        self.buffer(index).at
    }

    /// When Windows says it captured sample `index`, in seconds on the clock of [`qpc_seconds`].
    pub fn captured(&self, index: usize) -> f64 {
        let b = self.buffer(index);
        b.qpc as f64 / 1e7 + (index - b.first) as f64 / 48_000.0
    }

    fn buffer(&self, index: usize) -> &Buffer {
        &self.buffers[self.buffers.partition_point(|b| b.first <= index) - 1]
    }
}

/// Records with the loop of the host's capture. `ask_default` also makes its once-a-second query
/// of the default device, which the host skips when it is given a device by name.
pub fn record(
    device_id: &str,
    buffer: Duration,
    ask_default: bool,
    stop: &AtomicBool,
) -> Result<Recording> {
    let _thread = AudioThread::enter()?;
    // SAFETY: no pointers; closed by Event.
    let event = Event(unsafe { CreateEventW(None, false, false, None)? });
    let client = client(
        device_id,
        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        buffer,
    )?;
    // SAFETY: declared before the client, so the event outlives it.
    unsafe { client.SetEventHandle(event.0)? };
    // SAFETY: COM call on an initialised client.
    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
    let mut out = Recording {
        // Growing a long recording would stall this thread.
        left: Vec::with_capacity(48_000 * 200),
        buffers: Vec::with_capacity(100 * 200),
        // SAFETY: COM call on an initialised client.
        buffer_size: unsafe { client.GetBufferSize()? },
        ..Recording::default()
    };
    // SAFETY: COM call on an initialised client.
    unsafe { client.Start()? };
    let mut asked = Instant::now();
    let mut looked = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: `event` is a valid handle.
        unsafe { WaitForSingleObject(event.0, 5) };
        let now = Instant::now();
        out.longest_wait = out.longest_wait.max(now - looked);
        looked = now;
        // SAFETY: COM call on a started client.
        while unsafe { capture.GetNextPacketSize()? } > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
            let (mut device_position, mut qpc) = (0, 0);
            // SAFETY: COM call on a started client.
            let queued = unsafe { client.GetCurrentPadding()? };
            // SAFETY: every pointer is to a local that outlives the call.
            unsafe {
                capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut device_position),
                    Some(&mut qpc),
                )?
            };
            out.buffers.push(Buffer {
                at: Instant::now(),
                first: out.left.len(),
                frames,
                flags,
                device_position,
                qpc,
                queued,
            });
            if data.is_null() {
                out.left.resize(out.left.len() + frames as usize, 0.0);
            } else {
                // SAFETY: the buffer holds `frames` stereo float frames until ReleaseBuffer.
                let samples =
                    unsafe { std::slice::from_raw_parts(data as *const f32, frames as usize * 2) };
                for frame in samples.chunks_exact(2) {
                    let peak = frame[0].abs().max(frame[1].abs());
                    out.peak = out.peak.max(peak);
                    out.over += usize::from(peak > 1.0);
                    out.left.push(frame[0]);
                }
            }
            // SAFETY: releases what GetBuffer returned.
            unsafe { capture.ReleaseBuffer(frames)? };
        }
        if ask_default && asked.elapsed() >= Duration::from_secs(1) {
            asked = Instant::now();
            let _ = default_id(eRender, eConsole);
            out.queries.push((asked, asked.elapsed()));
        }
    }
    // SAFETY: COM call on an initialised client.
    unsafe { client.Stop()? };
    Ok(out)
}

pub fn record_for(device_id: &str, time: Duration) -> Result<Recording> {
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let recorder = s.spawn(|| record(device_id, Duration::from_millis(100), false, &stop));
        std::thread::sleep(time);
        stop.store(true, Ordering::Relaxed);
        recorder.join().unwrap()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_parts_two_sounds_and_a_short_rest_does_not() {
        let mut samples = vec![0.1f32; 2 * 48_000];
        // The left channel alone at zero, then both for just under a pause, then for a whole one.
        samples[2 * 1_000] = 0.0;
        samples[2 * 5_000..2 * (5_000 + PAUSE - 1)].fill(0.0);
        samples[2 * 20_000..2 * (20_000 + PAUSE)].fill(-0.0);
        assert_eq!(sounds(&samples), [0..20_000, 20_000 + PAUSE..48_000]);
        assert_eq!(sounds(&[0.0; 2 * PAUSE]), []);
    }
}
