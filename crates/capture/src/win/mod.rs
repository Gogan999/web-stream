//! Windows capture/encode pipeline.

mod convert;
mod display;
mod duplication;
mod encode;
pub(crate) mod experiment;
mod gputime;
mod mf;
mod mode;
mod nvenc;
mod pipeline;
mod recover;

use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::Interface;
use ws_proto::DisplayInfo;

pub(crate) use mode::{restore_display_mode, set_display_mode};
pub(crate) use pipeline::start;

use crate::{CaptureError, Result};

pub(crate) fn list_displays() -> Result<Vec<DisplayInfo>> {
    init_process();
    Ok(display::enumerate()?.into_iter().map(|o| o.info).collect())
}

/// The hardware encoders on each adapter, probed on a thread of its own so the caller's COM state
/// is left alone, the LUID of every adapter looked at (see [`luid_key`]), and those whose probe
/// failed.
pub(crate) fn probe_encoders() -> crate::ProbeResult {
    let once_per_gpu = !crate::ttff_old();
    let probe = std::thread::Builder::new()
        .name("ws-encoder-probe".into())
        .spawn(move || {
            mf::init_com();
            probe_adapters(once_per_gpu)
        });
    let result: crate::ProbeResult = match probe.map(|t| t.join()) {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            tracing::debug!("encoder probe panicked");
            Default::default()
        }
        Err(e) => {
            tracing::debug!("encoder probe thread: {e}");
            Default::default()
        }
    };
    for e in &result.found {
        let codecs: Vec<_> = e.codecs.iter().map(|c| c.codec).collect();
        tracing::info!(backend = e.backend.name(), adapter = %e.adapter, ?codecs, "hardware encoder");
    }
    result
}

/// What makes two DXGI adapters the same GPU model on the same driver, and so give the same probe
/// result: the PCI IDs and the name. DXGI can list one GPU more than once (one probe on the GOAL-50
/// test PC found its RTX 3080 three times, each costing a D3D11 device, an NVENC session and a Media Foundation
/// search, ~55 ms apiece); two identical cards would also probe the same, and the pipeline matches
/// encoders to its GPU by name, so one entry serves them all.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AdapterKey {
    vendor: u32,
    device: u32,
    subsys: u32,
    revision: u32,
    name: String,
}

/// Whether each key is the first of its kind in `keys`.
fn first_of_each<K: PartialEq>(keys: &[K]) -> Vec<bool> {
    keys.iter()
        .enumerate()
        .map(|(i, k)| !keys[..i].contains(k))
        .collect()
}

/// The LUIDs of the adapters whose key is that of an adapter whose probe failed (`failed`, by index
/// into `keys`): an adapter left out as a duplicate shares its probe's result, failure included.
fn failed_luids<K: PartialEq>(keys: &[K], luids: &[u64], failed: &[usize]) -> Vec<u64> {
    keys.iter()
        .zip(luids)
        .filter(|(k, _)| failed.iter().any(|&i| keys[i] == **k))
        .map(|(_, &luid)| luid)
        .collect()
}

/// An adapter LUID as one number, for [`crate::encoders_on`].
pub(crate) fn luid_key(luid: windows::Win32::Foundation::LUID) -> u64 {
    (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart)
}

/// Probes every hardware adapter, or with `once_per_gpu` one adapter per [`AdapterKey`].
fn probe_adapters(once_per_gpu: bool) -> crate::ProbeResult {
    use crate::caps::{EncoderBackend, EncoderInfo};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    // SAFETY: no preconditions; the factory is a COM object the wrapper releases.
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!("encoder probe: CreateDXGIFactory1: {e}");
            return Default::default();
        }
    };
    let mut adapters: Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)> = Vec::new();
    for index in 0.. {
        // SAFETY: enumeration stops at the first index past the end (DXGI_ERROR_NOT_FOUND).
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: `adapter` is a live adapter from the enumeration above.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        adapters.push((adapter, desc));
    }
    let keys: Vec<AdapterKey> = adapters
        .iter()
        .map(|(_, d)| AdapterKey {
            vendor: d.VendorId,
            device: d.DeviceId,
            subsys: d.SubSysId,
            revision: d.Revision,
            name: display::adapter_name(&d.Description),
        })
        .collect();
    let probe = if once_per_gpu {
        first_of_each(&keys)
    } else {
        vec![true; keys.len()]
    };
    let luids: Vec<u64> = adapters
        .iter()
        .map(|(_, d)| luid_key(d.AdapterLuid))
        .collect();
    ws_diag::diag!(
        "encoder_probe_adapters",
        "listed={} probed={} luids={luids:x?}",
        adapters.len(),
        probe.iter().filter(|p| **p).count()
    );
    let mut found = Vec::new();
    // Probes that returned an error rather than a list, by index into `adapters`: the GPU or its
    // driver may not have been ready (the probe runs at host start, often at boot), so the cache
    // probes again when a pipeline opens on one (`crate::encoders_on`).
    let mut failed = Vec::new();
    for (i, (adapter, desc)) in adapters.iter().enumerate().filter(|(i, _)| probe[*i]) {
        let name = keys[i].name.clone();
        if desc.VendorId == NVIDIA {
            match Gpu::new(adapter).and_then(|gpu| crate::nvenc::probe(&nvenc::D3d::new(&gpu))) {
                Ok(codecs) if !codecs.is_empty() => found.push(EncoderInfo {
                    backend: EncoderBackend::Nvenc,
                    adapter: name.clone(),
                    codecs,
                }),
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(adapter = %name, "NVENC probe: {e}");
                    ws_diag::diag!(
                        "encoder_probe_failed",
                        "backend=nvenc adapter={name} error={e}"
                    );
                    failed.push(i);
                }
            }
        }
        match mf::probe(desc.AdapterLuid) {
            Ok(codecs) if !codecs.is_empty() => found.push(EncoderInfo {
                backend: EncoderBackend::MediaFoundation,
                adapter: name,
                codecs,
            }),
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(adapter = %name, "Media Foundation probe: {e}");
                ws_diag::diag!(
                    "encoder_probe_failed",
                    "backend=mf adapter={name} error={e}"
                );
                failed.push(i);
            }
        }
    }
    let failed = failed_luids(&keys, &luids, &failed);
    crate::ProbeResult {
        found,
        adapters: luids,
        failed,
    }
}

/// The PCI vendor ID of NVIDIA adapters.
pub(crate) const NVIDIA: u32 = 0x10de;

/// Opts the process into per-monitor DPI awareness, once, before DXGI is used.
fn init_process() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: takes a constant by value, and only fails if the awareness was already set.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        // Opt out of EcoQoS and timer-resolution throttling.
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: the pseudo handle is always valid, and the pointer and size are those of `state`,
        // the structure this class takes, live for the call.
        let _ = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                std::ptr::from_ref(&state).cast(),
                std::mem::size_of_val(&state) as u32,
            )
        };
        set_gpu_scheduling_class();
    });
}

// The GPU scheduler's process classes (D3DKMT_SCHEDULINGPRIORITYCLASS).
const KMT_ABOVE_NORMAL: i32 = 3;
const KMT_HIGH: i32 = 4;
const KMT_REALTIME: i32 = 5;

#[link(name = "gdi32")]
unsafe extern "system" {
    /// Returns an NTSTATUS: 0 or positive is success.
    fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
}

/// Raises this process's GPU scheduling class as `WS_GPU_PRIORITY` asks: `off` (default),
/// `above`, `high`, `realtime`, or `auto` (the highest allowed); the outcome is logged.
fn set_gpu_scheduling_class() {
    let wanted: &[(&str, i32)] = match std::env::var("WS_GPU_PRIORITY")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "above" => &[("above-normal", KMT_ABOVE_NORMAL)],
        "high" => &[("high", KMT_HIGH)],
        "realtime" => &[("realtime", KMT_REALTIME)],
        "auto" => &[
            ("realtime", KMT_REALTIME),
            ("high", KMT_HIGH),
            ("above-normal", KMT_ABOVE_NORMAL),
        ],
        _ => {
            tracing::info!(
                "GPU scheduling class left at the system's choice (WS_GPU_PRIORITY=off)"
            );
            return;
        }
    };
    for &(name, class) in wanted {
        // SAFETY: gdi32 exports the function with the signature declared above. The pseudo handle
        // is always valid, and a class it does not allow comes back as a status.
        let status = unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) };
        if status >= 0 {
            tracing::info!("GPU scheduling class set to {name}");
            ws_diag::diag!("gpu_sched", "class={name} status=ok");
            return;
        }
        tracing::info!("GPU scheduling class {name} refused (NTSTATUS {status:#010x})");
        ws_diag::diag!("gpu_sched", "class={name} status={status:#010x}");
    }
}

/// Puts the calling thread in the MMCSS "Games" class for the life of the thread.
pub(crate) fn enter_mmcss() {
    use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
    let mut index = 0;
    // SAFETY: the task name is a NUL-terminated literal, and `index` is a live out parameter that
    // starts at 0, as a new task must.
    if let Err(e) = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Games"), &mut index) }
    {
        tracing::debug!("MMCSS Games class refused: {e}");
    }
}

fn win_err(what: &'static str) -> impl Fn(windows::core::Error) -> CaptureError {
    move |e| CaptureError::Platform(format!("{what}: {e}"))
}

/// A D3D11 device on the adapter that owns the captured output; capture, conversion and NVENC all
/// share it.
pub(crate) struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// Times the GPU passes of some frames; only the capture pipeline sets it, and only while
    /// diagnostics are on.
    pub timer: Option<gputime::GpuTimer>,
}

impl Gpu {
    pub(crate) fn new(adapter: &IDXGIAdapter1) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the adapter is live, and with one the driver type must be UNKNOWN and the
        // software module null, as here. The feature levels and out parameters live for the call.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(win_err("D3D11CreateDevice"))?;
        let device: ID3D11Device =
            device.ok_or(CaptureError::Platform("no D3D11 device".into()))?;
        let context = context.ok_or(CaptureError::Platform("no D3D11 context".into()))?;
        if let Ok(mt) = context.cast::<ID3D11Multithread>() {
            // SAFETY: a live interface of the context just made, which nothing else uses yet.
            let _ = unsafe { mt.SetMultithreadProtected(true) };
        }
        if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
            // Above 0 this needs the privilege to raise base priority, so it
            // is refused for an ordinary user's tray app: say so once.
            static LOGGED: std::sync::Once = std::sync::Once::new();
            // SAFETY: a live interface of the device just made; a refusal is returned as an error.
            let result = unsafe { dxgi.SetGPUThreadPriority(7) };
            LOGGED.call_once(|| match &result {
                Ok(()) => tracing::info!("GPU thread priority 7 granted"),
                Err(e) => tracing::info!("GPU thread priority 7 refused: {e}"),
            });
        }
        Ok(Self {
            device,
            context,
            timer: None,
        })
    }

    /// Whether the device is gone for good (the driver was reset or updated, or the GPU removed):
    /// only a new one can capture or encode again.
    pub(crate) fn lost(&self) -> bool {
        // SAFETY: no preconditions.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(device: u32, name: &str) -> AdapterKey {
        AdapterKey {
            vendor: NVIDIA,
            device,
            subsys: 1,
            revision: 0,
            name: name.into(),
        }
    }

    #[test]
    fn a_gpu_listed_three_times_is_probed_once() {
        let rtx = key(0x2206, "NVIDIA GeForce RTX 3080");
        let other = key(0x56a0, "Intel(R) Arc(TM) A770");
        assert_eq!(
            first_of_each(&[rtx.clone(), rtx.clone(), other.clone(), rtx]),
            [true, false, true, false]
        );
        assert_eq!(first_of_each(&[other]), [true]);
        assert!(first_of_each::<AdapterKey>(&[]).is_empty());
    }

    #[test]
    fn a_failed_probe_covers_the_duplicates_it_stood_for() {
        let rtx = key(0x2206, "NVIDIA GeForce RTX 3080");
        let other = key(0x56a0, "Intel(R) Arc(TM) A770");
        let keys = [rtx.clone(), rtx.clone(), other, rtx];
        let luids = [1, 2, 3, 4];
        // The RTX was probed once, at index 0, and failed.
        assert_eq!(failed_luids(&keys, &luids, &[0]), [1, 2, 4]);
        assert_eq!(failed_luids(&keys, &luids, &[2]), [3]);
        assert!(failed_luids(&keys, &luids, &[]).is_empty());
    }

    #[test]
    fn luids_keep_both_halves() {
        use windows::Win32::Foundation::LUID;
        let a = luid_key(LUID {
            LowPart: 0x1234,
            HighPart: 0,
        });
        let b = luid_key(LUID {
            LowPart: 0x1234,
            HighPart: 1,
        });
        let c = luid_key(LUID {
            LowPart: 0x1234,
            HighPart: -1,
        });
        assert_eq!(a, 0x1234);
        assert_eq!(b, 0x1_0000_1234);
        assert_eq!(c, 0xffff_ffff_0000_1234);
    }
}
