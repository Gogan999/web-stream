//! NVENC encoder session, configured for interactive streaming: ultra-low-latency tuning at the
//! preset [`crate::tuning`] picks for the config's quality, CBR with a VBV of about one frame and a
//! quarter-resolution first pass, no B-frames, an infinite GOP, and parameter sets repeated on every
//! IDR, reading frames from a [`Device`].

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ws_nvenc_sys as nv;
use ws_proto::lock::IgnorePoison;
use ws_proto::{VideoCodec, VideoConfig};

use crate::encode::nearest_taken;
pub(crate) use crate::encode::{EncodeTiming, Encoded, Finished};
use crate::experiment::{Overrides, Settings};
use crate::{CaptureError, Result};

/// The graphics device NVENC reads input frames from.
pub(crate) trait Device {
    /// What a frame is copied from.
    type Source: ?Sized;
    /// One slot's input buffer.
    type Buffer;
    const DEVICE_TYPE: nv::NV_ENC_DEVICE_TYPE;
    const RESOURCE_TYPE: nv::NV_ENC_INPUT_RESOURCE_TYPE;
    /// Completion events can be used (NVENC's async mode).
    const ASYNC: bool;

    /// The device handle for `nvEncOpenEncodeSessionEx`.
    fn handle(&self) -> *mut c_void;
    /// An NV12 buffer of `width` x `height` the encoder can read.
    fn buffer(&self, width: u32, height: u32) -> Result<Self::Buffer>;
    /// The resource to register for `buffer`, and its pitch (0 when the API knows it).
    fn resource(buffer: &Self::Buffer) -> (*mut c_void, u32);
    /// Copies `src` into `buffer` on the GPU.
    fn copy(&self, buffer: &Self::Buffer, src: &Self::Source) -> Result<()>;
    /// Runs first on the encoder's output thread.
    fn output_thread_init(&self) -> Box<dyn FnOnce() + Send>;
    fn create_event() -> Result<*mut c_void>;
    fn close_event(event: *mut c_void);
    /// Waits for `event`; false on timeout.
    fn wait_event(event: *mut c_void, timeout: Duration) -> bool;
}

/// The NVENC entry points from the driver's DLL, loaded once per process.
struct Api(nv::NV_ENCODE_API_FUNCTION_LIST);

// SAFETY: the function list is plain function pointers filled in once by the driver and never
// mutated afterwards; NVENC entry points are thread safe.
unsafe impl Send for Api {}
// SAFETY: shared use only reads the function pointers, which never change, and calls through them
// are thread safe as above.
unsafe impl Sync for Api {}

fn api() -> Result<&'static nv::NV_ENCODE_API_FUNCTION_LIST> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map(|a| &a.0)
        .map_err(|e| CaptureError::NoEncoder(e.clone()))
}

type EntryPoints = (
    nv::NvEncodeAPIGetMaxSupportedVersionFn,
    nv::NvEncodeAPICreateInstanceFn,
);

#[cfg(windows)]
fn entry_points() -> std::result::Result<EntryPoints, String> {
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{s, w};
    // SAFETY: the name is a NUL-terminated literal, and only System32 is searched, so what loads is
    // the DLL the NVIDIA driver installed.
    let lib =
        unsafe { LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|e| format!("NVIDIA driver not found (nvEncodeAPI64.dll): {e}"))?;
    // The module stays loaded for the life of the process.
    // SAFETY: `lib` was loaded above and is never freed, and the name is a NUL-terminated literal.
    let max_version = unsafe { GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion")) }
        .ok_or("NvEncodeAPIGetMaxSupportedVersion missing")?;
    // SAFETY: as above: `lib` stays loaded and the name is a NUL-terminated literal.
    let create = unsafe { GetProcAddress(lib, s!("NvEncodeAPICreateInstance")) }
        .ok_or("NvEncodeAPICreateInstance missing")?;
    // SAFETY: signatures match nvEncodeAPI.h.
    let max_version: nv::NvEncodeAPIGetMaxSupportedVersionFn =
        unsafe { std::mem::transmute(max_version) };
    // SAFETY: as above: the signature matches nvEncodeAPI.h.
    let create: nv::NvEncodeAPICreateInstanceFn = unsafe { std::mem::transmute(create) };
    Ok((max_version, create))
}

#[cfg(target_os = "linux")]
fn entry_points() -> std::result::Result<EntryPoints, String> {
    // SAFETY: loading the NVIDIA driver library runs no initializers with preconditions.
    let lib = unsafe { libloading::Library::new("libnvidia-encode.so.1") }
        .map_err(|e| format!("NVIDIA driver not found (libnvidia-encode.so.1): {e}"))?;
    // SAFETY: signatures match nvEncodeAPI.h.
    let points = unsafe {
        let max_version = *lib
            .get::<nv::NvEncodeAPIGetMaxSupportedVersionFn>(b"NvEncodeAPIGetMaxSupportedVersion\0")
            .map_err(|e| e.to_string())?;
        let create = *lib
            .get::<nv::NvEncodeAPICreateInstanceFn>(b"NvEncodeAPICreateInstance\0")
            .map_err(|e| e.to_string())?;
        (max_version, create)
    };
    // The library stays loaded for the life of the process.
    std::mem::forget(lib);
    Ok(points)
}

fn load_api() -> std::result::Result<Api, String> {
    let (max_version, create) = entry_points()?;

    let mut driver_version = 0u32;
    check(
        // SAFETY: the pointer has its nvEncodeAPI.h signature, and writes one u32 to a live local.
        unsafe { max_version(&mut driver_version) },
        "NvEncodeAPIGetMaxSupportedVersion",
    )
    .map_err(|e| e.to_string())?;
    if driver_version < nv::REQUIRED_DRIVER_API_VERSION {
        return Err(format!(
            "NVIDIA driver supports NVENC API {}.{}, need {}.{} (update the driver)",
            driver_version >> 4,
            driver_version & 0xf,
            nv::NVENCAPI_MAJOR_VERSION,
            nv::NVENCAPI_MINOR_VERSION
        ));
    }

    let mut list = nv::NV_ENCODE_API_FUNCTION_LIST {
        version: nv::NV_ENCODE_API_FUNCTION_LIST_VER,
        ..Default::default()
    };
    // SAFETY: the pointer has its nvEncodeAPI.h signature. `list` is live and carries the version
    // it was built for, which the driver was just checked to support.
    check(unsafe { create(&mut list) }, "NvEncodeAPICreateInstance").map_err(|e| e.to_string())?;
    Ok(Api(list))
}

fn check(status: nv::NVENCSTATUS, what: &str) -> Result<()> {
    if status == nv::NVENCSTATUS::NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(CaptureError::Platform(format!(
            "{what} failed: NVENCSTATUS {}",
            status.0
        )))
    }
}

macro_rules! call {
    ($api:expr, $f:ident ( $($arg:expr),* $(,)? )) => {{
        let f = $api.$f.ok_or(CaptureError::Platform(concat!(stringify!($f), " missing").into()))?;
        f($($arg),*)
    }};
}

/// Frames in the encoder at once: one being encoded while the next is copied in and queued behind
/// it.
pub(crate) const SLOTS: usize = 2;
/// A frame not out of the encoder in this long means the GPU hung.
pub(crate) const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// How long after the completion event the lock is retried by yielding rather than sleeping.
const LOCK_SPIN_WINDOW: Duration = Duration::from_micros(500);
/// The sleep between attempts once the spin window has passed.
const LOCK_SLEEP: Duration = Duration::from_millis(1);

/// What to do after the lock answered `NV_ENC_ERR_LOCK_BUSY`.
#[derive(Debug, PartialEq, Eq)]
enum LockBackoff {
    /// Try again at once.
    Now,
    /// Give up the time slice, then try again.
    Yield,
    /// Sleep this long, then try again.
    Sleep(Duration),
    /// The frame has not become lockable within `FRAME_TIMEOUT`.
    GiveUp,
}

/// The retry policy for a busy lock, given the time since the completion event and how many retries
/// have been made.
fn lock_backoff(since_completed: Duration, retries: u32) -> LockBackoff {
    if since_completed >= FRAME_TIMEOUT {
        LockBackoff::GiveUp
    } else if retries == 0 {
        LockBackoff::Now
    } else if since_completed < LOCK_SPIN_WINDOW {
        LockBackoff::Yield
    } else {
        LockBackoff::Sleep(LOCK_SLEEP)
    }
}
/// Sent in place of a slot once a frame has failed: the encoder is done for.
pub(crate) const FAILED_SLOT: usize = usize::MAX;

/// An input buffer registered with the encoder, and the bitstream buffer its frame comes out
/// through.
struct Slot<B> {
    /// NV12 at the stream size: a copy of the converter's output, or drawn by the converter itself
    /// ([`NvEncoder::input`]).
    texture: B,
    registered: nv::NV_ENC_REGISTERED_PTR,
    bitstream: nv::NV_ENC_OUTPUT_PTR,
    /// Signalled when the frame is encoded; null when synchronous.
    event: *mut c_void,
    /// Mapped for a frame in the encoder; unmapped once the slot is back.
    mapped: nv::NV_ENC_INPUT_PTR,
}

/// Where the newest picture is, when the caller draws pictures straight into the slots
/// ([`NvEncoder::input`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drawn {
    /// Not in a slot: submitting copies the caller's own texture into one.
    Elsewhere,
    /// In this slot, or about to be drawn there. It is out on loan: not free, and not in the
    /// encoder.
    Lent(usize),
    /// In this slot, which has been submitted since: in the encoder, or free again. The encoder
    /// only reads it, so the picture is still there to submit again (an idle repeat).
    Submitted(usize),
}

/// A frame in the encoder, for the output thread.
struct Pending<M> {
    slot: usize,
    bitstream: nv::NV_ENC_OUTPUT_PTR,
    event: *mut c_void,
    before_slot: Instant,
    slot_taken: Instant,
    submitted: Instant,
    meta: M,
}

// SAFETY: the pointers are NVENC and event handles.
unsafe impl<M: Send> Send for Pending<M> {}

/// The encoder session, for the output thread.
#[derive(Clone, Copy)]
struct Session {
    api: &'static nv::NV_ENCODE_API_FUNCTION_LIST,
    encoder: *mut c_void,
}

// SAFETY: as for Pending; the session outlives the output thread.
unsafe impl Send for Session {}

/// An NVENC session that encodes in the background: [`Self::submit`] returns once the frame is
/// queued, and a thread of its own hands each finished frame to the callback given to
/// [`Self::new`], in order.
pub(crate) struct NvEncoder<D: Device, M: Send + 'static> {
    api: &'static nv::NV_ENCODE_API_FUNCTION_LIST,
    encoder: *mut c_void,
    device: D,
    init: Box<nv::NV_ENC_INITIALIZE_PARAMS>,
    config: Box<nv::NV_ENC_CONFIG>,
    fps: u32,
    vbv_frames: f64,
    keyframe_scale: u8,
    /// Fixed quantizer for this codec instead of a constant bitrate (the Source quality); the pacer
    /// holds the bitrate.
    fixed_qp: Option<u32>,
    /// The GPU can invalidate reference frames, and the config asks for it.
    can_invalidate: bool,
    /// Completion events (NVENC's async mode).
    async_mode: bool,
    slots: Vec<Slot<D::Buffer>>,
    /// Slots ready for a frame.
    free: Vec<usize>,
    drawn: Drawn,
    /// Slots the output thread is done with.
    returned: std_mpsc::Receiver<usize>,
    returned_tx: std_mpsc::Sender<usize>,
    pending: Option<std_mpsc::Sender<Pending<M>>>,
    output: Option<JoinHandle<()>>,
    /// What went wrong on the output thread, for the next submit to report.
    failed: Arc<Mutex<Option<String>>>,
    overrides: Overrides,
    /// What the preset config came back with.
    #[cfg_attr(not(windows), allow(dead_code))]
    preset_settings: Settings,
}

impl<D: Device, M: Send + 'static> NvEncoder<D, M> {
    /// Opens an encoder on `device` for `cfg`'s stream size.
    pub(crate) fn new(
        device: D,
        cfg: &VideoConfig,
        max: (u32, u32),
        on_output: impl FnMut(Finished<M>) + Send + 'static,
    ) -> Result<Self> {
        Self::with_overrides(device, cfg, max, Overrides::default(), on_output)
    }

    /// [`Self::new`] for quality experiments.
    pub(crate) fn with_overrides(
        device: D,
        cfg: &VideoConfig,
        max: (u32, u32),
        overrides: Overrides,
        on_output: impl FnMut(Finished<M>) + Send + 'static,
    ) -> Result<Self> {
        let api = api()?;
        let mut session = nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: D::DEVICE_TYPE,
            device: device.handle(),
            apiVersion: nv::NVENCAPI_VERSION,
            ..Default::default()
        };
        let mut encoder = ptr::null_mut();
        // SAFETY: both structures are live, and `session` carries its version. The device handle
        // belongs to `device`, which `Self` keeps for as long as the session is open.
        let status = unsafe { call!(api, nvEncOpenEncodeSessionEx(&mut session, &mut encoder)) };
        if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(CaptureError::NoEncoder(format!(
                "NVENC session failed to open on this adapter (NVENCSTATUS {})",
                status.0
            )));
        }
        let (returned_tx, returned) = std_mpsc::channel();
        let mut this = Self {
            api,
            encoder,
            device,
            init: Box::default(),
            config: Box::default(),
            fps: cfg.fps,
            vbv_frames: 1.0,
            keyframe_scale: 1,
            fixed_qp: None,
            can_invalidate: false,
            async_mode: false,
            slots: Vec::new(),
            free: Vec::new(),
            drawn: Drawn::Elsewhere,
            returned,
            returned_tx,
            pending: None,
            output: None,
            failed: Arc::default(),
            overrides,
            preset_settings: Settings::default(),
        };
        this.initialize(cfg, max)?;
        for _ in 0..SLOTS {
            this.add_slot(cfg.width, cfg.height)?;
        }
        this.free = (0..SLOTS).rev().collect();

        let (pending_tx, pending) = std_mpsc::channel();
        let session = Session { api, encoder };
        let (returned_tx, failed) = (this.returned_tx.clone(), this.failed.clone());
        let init = this.device.output_thread_init();
        this.output = Some(
            std::thread::Builder::new()
                .name("ws-encode-out".into())
                .spawn(move || {
                    init();
                    output_loop::<D, M>(session, pending, returned_tx, failed, on_output)
                })
                .map_err(|e| CaptureError::Platform(format!("spawn encoder output thread: {e}")))?,
        );
        this.pending = Some(pending_tx);
        tracing::info!(codec = ?cfg.codec, cfg.width, cfg.height, cfg.fps, cfg.bitrate_kbps, quality = ?cfg.quality, keyframe_scale = this.keyframe_scale, invalidation = this.can_invalidate, two_pass = this.config.rcParams.multiPass.0 != 0, async_mode = this.async_mode, "NVENC ready");
        Ok(this)
    }

    fn initialize(&mut self, cfg: &VideoConfig, max: (u32, u32)) -> Result<()> {
        let codec_guid = match cfg.codec {
            VideoCodec::H264 => nv::NV_ENC_CODEC_H264_GUID,
            VideoCodec::H265 => nv::NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::Av1 => nv::NV_ENC_CODEC_AV1_GUID,
        };
        let effort = crate::tuning::tuning(cfg);
        self.vbv_frames = self.overrides.vbv_frames(effort.vbv_frames);
        self.keyframe_scale = self.overrides.keyframe_scale(effort.keyframe_scale);
        self.fixed_qp = effort.source.then(|| source_qp(cfg.codec));
        let preset_guid = match self.overrides.preset(effort.preset) {
            1 => nv::NV_ENC_PRESET_P1_GUID,
            2 => nv::NV_ENC_PRESET_P2_GUID,
            3 => nv::NV_ENC_PRESET_P3_GUID,
            4 => nv::NV_ENC_PRESET_P4_GUID,
            5 => nv::NV_ENC_PRESET_P5_GUID,
            6 => nv::NV_ENC_PRESET_P6_GUID,
            _ => nv::NV_ENC_PRESET_P7_GUID,
        };
        let tuning = self.overrides.tuning();

        let mut preset = nv::NV_ENC_PRESET_CONFIG {
            version: nv::NV_ENC_PRESET_CONFIG_VER,
            presetCfg: nv::NV_ENC_CONFIG {
                version: nv::NV_ENC_CONFIG_VER,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the session opened in `with_overrides` is open until drop. `preset` is a live out
        // parameter, and it and the config in it carry their versions.
        let status = unsafe {
            call!(
                self.api,
                nvEncGetEncodePresetConfigEx(
                    self.encoder,
                    codec_guid,
                    preset_guid,
                    tuning,
                    &mut preset
                )
            )
        };
        if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(CaptureError::NoEncoder(format!(
                "{:?} is not supported by this GPU's NVENC ({})",
                cfg.codec,
                self.last_error(status)
            )));
        }

        self.can_invalidate = cfg.recover_drops
            && self
                .cap(
                    codec_guid,
                    nv::NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
                )
                .is_ok_and(|v| v > 0);
        let refs = if self.can_invalidate { DPB_FRAMES } else { 0 };
        self.async_mode = D::ASYNC
            && self
                .cap(
                    codec_guid,
                    nv::NV_ENC_CAPS::NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT,
                )
                .is_ok_and(|v| v > 0);

        self.preset_settings = Settings::read(cfg.codec, &preset.presetCfg);
        let mut config = preset.presetCfg;
        config.gopLength = nv::NVENC_INFINITE_GOPLENGTH;
        config.frameIntervalP = 1;
        config.profileGUID = match cfg.codec {
            VideoCodec::H264 => nv::NV_ENC_H264_PROFILE_HIGH_GUID,
            VideoCodec::H265 => nv::NV_ENC_HEVC_PROFILE_MAIN_GUID,
            VideoCodec::Av1 => nv::NV_ENC_AV1_PROFILE_MAIN_GUID,
        };
        apply_rate(
            &mut config,
            cfg.bitrate_kbps,
            cfg.fps,
            self.vbv_frames,
            self.fixed_qp,
        );
        config.rcParams.set_enableLookahead(0);
        config.rcParams.lookaheadDepth = 0;
        config.rcParams.multiPass = if self.fixed_qp.is_some() {
            nv::NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED
        } else {
            nv::NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION
        };
        // SAFETY: the union member matches the codec GUID chosen above.
        unsafe {
            let codec = &mut config.encodeCodecConfig;
            match cfg.codec {
                VideoCodec::H264 => {
                    let h = &mut codec.h264Config;
                    h.idrPeriod = nv::NVENC_INFINITE_GOPLENGTH;
                    if refs > 0 {
                        h.maxNumRefFrames = refs;
                    }
                    h.level = nv::NV_ENC_LEVEL::NV_ENC_LEVEL_H264_52.0;
                    h.set_repeatSPSPPS(1);
                    set_vui_bt709(&mut h.h264VUIParameters);
                }
                VideoCodec::H265 => {
                    let h = &mut codec.hevcConfig;
                    h.idrPeriod = nv::NVENC_INFINITE_GOPLENGTH;
                    if refs > 0 {
                        h.maxNumRefFramesInDPB = refs;
                    }
                    h.level = nv::NV_ENC_LEVEL::NV_ENC_LEVEL_HEVC_51.0;
                    h.tier = nv::NV_ENC_LEVEL::NV_ENC_TIER_HEVC_MAIN.0;
                    h.set_repeatSPSPPS(1);
                    set_vui_bt709(&mut h.hevcVUIParameters);
                }
                VideoCodec::Av1 => {
                    let a = &mut codec.av1Config;
                    a.idrPeriod = nv::NVENC_INFINITE_GOPLENGTH;
                    if refs > 0 {
                        a.maxNumRefFramesInDPB = refs;
                    }
                    a.level = nv::NV_ENC_LEVEL::NV_ENC_LEVEL_AV1_51.0;
                    a.tier = 0;
                    a.set_repeatSeqHdr(1);
                    // Low-overhead OBU stream, as the WebRTC AV1 payload expects.
                    a.set_outputAnnexBFormat(0);
                    a.colorPrimaries =
                        nv::NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                    a.transferCharacteristics =
                        nv::NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                    a.matrixCoefficients =
                        nv::NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
                    a.colorRange = 0;
                }
            }
        }
        self.overrides.apply(cfg.codec, &mut config);
        *self.config = config;

        *self.init = nv::NV_ENC_INITIALIZE_PARAMS {
            version: nv::NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: codec_guid,
            presetGUID: preset_guid,
            encodeWidth: cfg.width,
            encodeHeight: cfg.height,
            darWidth: cfg.width,
            darHeight: cfg.height,
            frameRateNum: cfg.fps,
            frameRateDen: 1,
            enableEncodeAsync: u32::from(self.async_mode),
            enablePTD: 1,
            encodeConfig: &mut *self.config,
            maxEncodeWidth: max.0.max(cfg.width),
            maxEncodeHeight: max.1.max(cfg.height),
            tuningInfo: tuning,
            ..Default::default()
        };
        // SAFETY: the session is open and `self.init` carries its version. Its `encodeConfig`
        // points into the box `self.config` owns, which lives as long as `self`.
        let mut status = unsafe {
            call!(
                self.api,
                nvEncInitializeEncoder(self.encoder, &mut *self.init)
            )
        };
        if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
            tracing::warn!(
                "encoder refused two-pass rate control ({}); using one pass",
                self.last_error(status)
            );
            self.config.rcParams.multiPass = nv::NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
            // SAFETY: as for the first attempt: its failure leaves the session open, and
            // `self.init` still points at the live config.
            status = unsafe {
                call!(
                    self.api,
                    nvEncInitializeEncoder(self.encoder, &mut *self.init)
                )
            };
        }
        if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(CaptureError::NoEncoder(format!(
                "nvEncInitializeEncoder: {}",
                self.last_error(status)
            )));
        }
        Ok(())
    }

    /// Adds an input texture of `width` x `height`, with its bitstream buffer and, in async mode,
    /// its completion event.
    fn add_slot(&mut self, width: u32, height: u32) -> Result<()> {
        let texture = self.device.buffer(width, height)?;
        let mut bs = nv::NV_ENC_CREATE_BITSTREAM_BUFFER {
            version: nv::NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
            ..Default::default()
        };
        self.check(
            // SAFETY: the session is open, and `bs` is a live structure with its version set.
            unsafe { call!(self.api, nvEncCreateBitstreamBuffer(self.encoder, &mut bs)) },
            "nvEncCreateBitstreamBuffer",
        )?;
        self.slots.push(Slot {
            texture,
            registered: ptr::null_mut(),
            bitstream: bs.bitstreamBuffer,
            event: ptr::null_mut(),
            mapped: ptr::null_mut(),
        });
        let index = self.slots.len() - 1;
        if self.async_mode {
            let event = D::create_event()?;
            self.slots[index].event = event;
            // SAFETY: plain data; zero is every reserved field's value.
            let mut params: nv::NV_ENC_EVENT_PARAMS = unsafe { std::mem::zeroed() };
            params.version = nv::NV_ENC_EVENT_PARAMS_VER;
            params.completionEvent = event;
            // SAFETY: the session is open, `params` is live with its version set, and the event in
            // it was just created. It is closed only after it is unregistered, or if this call
            // refuses it.
            let status =
                unsafe { call!(self.api, nvEncRegisterAsyncEvent(self.encoder, &mut params)) };
            if let Err(e) = self.check(status, "nvEncRegisterAsyncEvent") {
                D::close_event(event);
                self.slots[index].event = ptr::null_mut();
                return Err(e);
            }
        }
        self.register(index, width, height)
    }

    fn register(&mut self, index: usize, width: u32, height: u32) -> Result<()> {
        let (resource, pitch) = D::resource(&self.slots[index].texture);
        let mut reg = nv::NV_ENC_REGISTER_RESOURCE {
            version: nv::NV_ENC_REGISTER_RESOURCE_VER,
            resourceType: D::RESOURCE_TYPE,
            width,
            height,
            pitch,
            resourceToRegister: resource,
            bufferFormat: nv::NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12,
            bufferUsage: nv::NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE,
            ..Default::default()
        };
        // SAFETY: the session is open and `reg` is live with its version set. The resource is the
        // slot's own buffer, which is dropped or replaced only after it is unregistered.
        let status = unsafe { call!(self.api, nvEncRegisterResource(self.encoder, &mut reg)) };
        self.check(status, "nvEncRegisterResource")?;
        self.slots[index].registered = reg.registeredResource;
        Ok(())
    }

    fn unregister(&mut self, index: usize) {
        self.unmap(index);
        let slot = &mut self.slots[index];
        if !slot.registered.is_null() {
            if let Some(f) = self.api.nvEncUnregisterResource {
                // SAFETY: the handle came from nvEncRegisterResource on this session, which is
                // still open, and is cleared below so it is unregistered once. `unmap` above gave
                // back the slot's mapping of it.
                unsafe { f(self.encoder, slot.registered) };
            }
            slot.registered = ptr::null_mut();
        }
    }

    fn unmap(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !slot.mapped.is_null() {
            if let Some(f) = self.api.nvEncUnmapInputResource {
                // SAFETY: the mapping came from nvEncMapInputResource on this session, which is
                // still open, and is cleared below so it is given back once. Its frame has come out
                // of the encoder or was refused; only after a failure can one still be in there,
                // and then this is `drop`, which closes the session next.
                unsafe { f(self.encoder, slot.mapped) };
            }
            slot.mapped = ptr::null_mut();
        }
    }

    /// Changes the encoded size in place; the next frame is an IDR.
    pub(crate) fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width > self.init.maxEncodeWidth || height > self.init.maxEncodeHeight {
            return Err(CaptureError::InvalidConfig(format!(
                "{width}x{height} is larger than the encoder was opened for ({}x{})",
                self.init.maxEncodeWidth, self.init.maxEncodeHeight
            )));
        }
        self.drain()?;
        for index in 0..self.slots.len() {
            self.unregister(index);
        }
        let previous = (
            self.init.encodeWidth,
            self.init.encodeHeight,
            self.init.darWidth,
            self.init.darHeight,
        );
        self.init.encodeWidth = width;
        self.init.encodeHeight = height;
        self.init.darWidth = width;
        self.init.darHeight = height;
        let mut params = nv::NV_ENC_RECONFIGURE_PARAMS {
            version: nv::NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: *self.init,
            ..Default::default()
        };
        params.set_resetEncoder(1);
        params.set_forceIDR(1);
        // SAFETY: the session is open and `params` is live with its version set; the config its
        // `encodeConfig` points at is the box `self` owns. `drain` left no frame in the encoder.
        let status = unsafe { call!(self.api, nvEncReconfigureEncoder(self.encoder, &mut params)) };
        if let Err(e) = self.check(status, "nvEncReconfigureEncoder (resize)") {
            (
                self.init.encodeWidth,
                self.init.encodeHeight,
                self.init.darWidth,
                self.init.darHeight,
            ) = previous;
            return Err(e);
        }
        // The new textures are blank, so no slot holds the newest picture any more.
        if let Drawn::Lent(index) = std::mem::replace(&mut self.drawn, Drawn::Elsewhere) {
            self.free.push(index);
        }
        for index in 0..self.slots.len() {
            self.slots[index].texture = self.device.buffer(width, height)?;
            self.register(index, width, height)?;
        }
        Ok(())
    }

    /// Waits until every frame in the encoder has come out.
    pub(crate) fn drain(&mut self) -> Result<()> {
        // A slot on loan is not in the encoder, so it never comes back from it.
        let lent = usize::from(matches!(self.drawn, Drawn::Lent(_)));
        while self.free.len() + lent < self.slots.len() {
            let slot = self.returned_slot()?;
            self.free.push(slot);
        }
        for index in 0..self.slots.len() {
            self.unmap(index);
        }
        Ok(())
    }

    /// A slot for the next frame, waiting for one to come back if the encoder holds them all.
    fn take_slot(&mut self) -> Result<usize> {
        let slot = match self.free.pop() {
            Some(slot) => slot,
            None => self.returned_slot()?,
        };
        self.unmap(slot);
        Ok(slot)
    }

    /// The next slot the output thread gives back.
    fn returned_slot(&mut self) -> Result<usize> {
        match self.returned.recv_timeout(FRAME_TIMEOUT * 2) {
            Ok(FAILED_SLOT) => Err(self.failure()),
            Ok(slot) => Ok(slot),
            Err(_) => Err(CaptureError::Platform(
                "the encoder stopped returning frames".into(),
            )),
        }
    }

    /// Why the output thread gave up.
    fn failure(&self) -> CaptureError {
        let e = self.failed.lock().ignore_poison().take();
        CaptureError::Platform(e.unwrap_or_else(|| "a frame failed in the encoder".into()))
    }

    /// The slot texture to draw the next picture into, which [`Self::submit`] then encodes where it
    /// is instead of copying it in. The same slot again until it is submitted, so a newer picture
    /// replaces one that was never encoded. Doesn't wait: with every slot in the encoder this is
    /// `None`, the caller draws into a texture of its own, and submitting copies that one.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn input(&mut self) -> Result<Option<&D::Buffer>> {
        while let Ok(slot) = self.returned.try_recv() {
            if slot == FAILED_SLOT {
                return Err(self.failure());
            }
            self.free.push(slot);
        }
        let index = match self.drawn {
            Drawn::Lent(index) => index,
            Drawn::Elsewhere | Drawn::Submitted(_) => {
                let Some(index) = self.free.pop() else {
                    self.drawn = Drawn::Elsewhere;
                    return Ok(None);
                };
                // The encoder must be done with the texture before anything draws on it.
                self.unmap(index);
                self.drawn = Drawn::Lent(index);
                index
            }
        };
        Ok(Some(&self.slots[index].texture))
    }

    /// The slot that already holds the newest picture, ready to submit. If the encoder still has it
    /// (a repeat right behind the frame it repeats), waits for it: a texture can't be mapped twice,
    /// and the wait is at most what the encoder has queued.
    fn take_drawn(&mut self) -> Result<Option<usize>> {
        let index = match self.drawn {
            Drawn::Elsewhere => return Ok(None),
            Drawn::Lent(index) => index,
            Drawn::Submitted(index) => loop {
                if let Some(at) = self.free.iter().position(|&slot| slot == index) {
                    self.free.remove(at);
                    self.unmap(index);
                    break index;
                }
                let slot = self.returned_slot()?;
                self.free.push(slot);
            },
        };
        self.drawn = Drawn::Submitted(index);
        Ok(Some(index))
    }

    /// Queues the newest picture for encoding and returns; the frame comes out on the output thread
    /// with `meta`. The picture is the one drawn into the last [`Self::input`], or else `src`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit(
        &mut self,
        src: &D::Source,
        timestamp: u64,
        force_idr: bool,
        intra: bool,
        kbps: Option<u32>,
        meta: M,
    ) -> Result<()> {
        if let Some(e) = self.failed.lock().ignore_poison().take() {
            return Err(CaptureError::Platform(e));
        }
        let before_slot = Instant::now();
        let drawn = self.take_drawn()?;
        let index = match drawn {
            Some(index) => index,
            None => self.take_slot()?,
        };
        let slot_taken = Instant::now();
        let copy = drawn.is_none().then_some(src);
        let result = self.submit_to(index, copy, timestamp, force_idr, intra, kbps);
        let Err(e) = result else {
            let slot = &self.slots[index];
            let pending = Pending {
                slot: index,
                bitstream: slot.bitstream,
                event: slot.event,
                before_slot,
                slot_taken,
                submitted: Instant::now(),
                meta,
            };
            return match self.pending.as_ref().map(|p| p.send(pending)) {
                Some(Ok(())) => Ok(()),
                _ => Err(CaptureError::Platform(
                    "the encoder output thread stopped".into(),
                )),
            };
        };
        self.unmap(index);
        self.free.push(index);
        Err(e)
    }

    /// Encodes the slot `index`, after copying `copy` into it if there is one.
    #[allow(clippy::too_many_arguments)]
    fn submit_to(
        &mut self,
        index: usize,
        copy: Option<&D::Source>,
        timestamp: u64,
        force_idr: bool,
        intra: bool,
        kbps: Option<u32>,
    ) -> Result<()> {
        if let Some(src) = copy {
            self.device.copy(&self.slots[index].texture, src)?;
        }
        let mut map = nv::NV_ENC_MAP_INPUT_RESOURCE {
            version: nv::NV_ENC_MAP_INPUT_RESOURCE_VER,
            registeredResource: self.slots[index].registered,
            ..Default::default()
        };
        // SAFETY: the session is open and `map` is live with its version set. The slot's buffer is
        // registered with it, and not mapped: `take_slot`, or `input` or `take_drawn` for a picture
        // drawn into it, unmapped it.
        let status = unsafe { call!(self.api, nvEncMapInputResource(self.encoder, &mut map)) };
        self.check(status, "nvEncMapInputResource")?;
        self.slots[index].mapped = map.mappedResource;

        let big_keyframe = (force_idr || intra) && self.keyframe_scale > 1;
        // A change that arrives with a keyframe already sizes it, and stays after it.
        let rate = kbps.unwrap_or(self.kbps());
        if big_keyframe {
            let vbv = self
                .overrides
                .keyframe_vbv(self.vbv_frames, self.keyframe_scale);
            if let Err(e) = self.reconfigure_rate(rate, vbv, self.keyframe_scale) {
                tracing::debug!("larger keyframe budget refused: {e}");
            }
        } else if let Some(kbps) = kbps {
            if let Err(e) = self.change_rate(kbps) {
                tracing::debug!("bitrate change to {kbps} kbps refused: {e}");
            }
        }
        let mut flags = 0;
        if force_idr {
            flags |= nv::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR.0
                | nv::NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS.0;
        }
        let slot = &self.slots[index];
        let mut pic = nv::NV_ENC_PIC_PARAMS {
            version: nv::NV_ENC_PIC_PARAMS_VER,
            inputWidth: self.init.encodeWidth,
            inputHeight: self.init.encodeHeight,
            encodePicFlags: flags,
            inputTimeStamp: timestamp,
            inputBuffer: map.mappedResource,
            outputBitstream: slot.bitstream,
            completionEvent: slot.event,
            bufferFmt: map.mappedBufferFmt,
            pictureStruct: nv::NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME,
            ..Default::default()
        };
        // SAFETY: the session is open and `pic` is live with its version set. The input was mapped
        // above, and the bitstream buffer and event belong to the slot taken for this frame, which
        // is not in the encoder.
        let status = unsafe { call!(self.api, nvEncEncodePicture(self.encoder, &mut pic)) };
        if big_keyframe {
            // `rate` again, not `self.kbps()`: a refused keyframe budget left the old rate.
            if let Err(e) = self.change_rate(rate) {
                tracing::warn!("restoring the frame budget after a keyframe failed: {e}");
            }
        }
        self.check(status, "nvEncEncodePicture")
    }

    /// Stops the encoder referencing the frame encoded with `timestamp`.
    pub(crate) fn invalidate(&mut self, timestamp: u64) -> Result<()> {
        if !self.can_invalidate {
            return Err(CaptureError::Platform(
                "reference invalidation not available".into(),
            ));
        }
        // SAFETY: the session is open and was set up for invalidation (`can_invalidate`). The
        // timestamp is passed by value; the driver looks it up and never follows it as a pointer.
        let status = unsafe { call!(self.api, nvEncInvalidateRefFrames(self.encoder, timestamp)) };
        self.check(status, "nvEncInvalidateRefFrames")
    }

    /// What the preset returned, and what the encoder was initialized with.
    #[cfg(windows)]
    pub(crate) fn settings(&self, codec: VideoCodec) -> (Settings, Settings) {
        (self.preset_settings, Settings::read(codec, &self.config))
    }

    /// [`Self::cap`] for quality experiments.
    #[cfg(windows)]
    pub(crate) fn capability(&self, codec: VideoCodec, cap: nv::NV_ENC_CAPS) -> Result<i32> {
        let guid = match codec {
            VideoCodec::H264 => nv::NV_ENC_CODEC_H264_GUID,
            VideoCodec::H265 => nv::NV_ENC_CODEC_HEVC_GUID,
            VideoCodec::Av1 => nv::NV_ENC_CODEC_AV1_GUID,
        };
        self.cap(guid, cap)
    }

    pub(crate) fn can_invalidate(&self) -> bool {
        self.can_invalidate
    }

    /// The bitrate the encoder is running at.
    pub(crate) fn bitrate_kbps(&self) -> u32 {
        self.kbps()
    }

    fn kbps(&self) -> u32 {
        self.config.rcParams.averageBitRate / 1000
    }

    /// Changes the bitrate for ordinary frames. If `kbps` is refused, goes as near to it as the
    /// encoder takes, and still returns the error.
    fn change_rate(&mut self, kbps: u32) -> Result<()> {
        let result = self.reconfigure_rate(kbps, self.vbv_frames, 1);
        if result.is_err() {
            nearest_taken(self.kbps(), kbps, |k| {
                self.reconfigure_rate(k, self.vbv_frames, 1).is_ok()
            });
        }
        result
    }

    fn reconfigure_rate(&mut self, kbps: u32, vbv_frames: f64, keyframe_scale: u8) -> Result<()> {
        let previous = self.config.rcParams;
        apply_rate(&mut self.config, kbps, self.fps, vbv_frames, self.fixed_qp);
        self.config.rcParams.lowDelayKeyFrameScale = keyframe_scale;
        let mut params = nv::NV_ENC_RECONFIGURE_PARAMS {
            version: nv::NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: *self.init,
            ..Default::default()
        };
        // SAFETY: the session is open and `params` is live with its version set; the config its
        // `encodeConfig` points at is the box `self` owns.
        let status = unsafe { call!(self.api, nvEncReconfigureEncoder(self.encoder, &mut params)) };
        let result = self.check(status, "nvEncReconfigureEncoder");
        if result.is_err() {
            self.config.rcParams = previous;
        }
        result
    }

    fn check(&self, status: nv::NVENCSTATUS, what: &str) -> Result<()> {
        if status == nv::NVENCSTATUS::NV_ENC_SUCCESS {
            Ok(())
        } else {
            Err(CaptureError::Platform(format!(
                "{what}: {}",
                self.last_error(status)
            )))
        }
    }

    /// One capability of this GPU's encoder for `codec`.
    fn cap(&self, codec: nv::GUID, cap: nv::NV_ENC_CAPS) -> Result<i32> {
        let mut param = nv::NV_ENC_CAPS_PARAM {
            version: nv::NV_ENC_CAPS_PARAM_VER,
            capsToQuery: cap,
            ..Default::default()
        };
        let mut value = 0;
        // SAFETY: the session is open, `param` is live with its version set, and `value` is a live
        // out parameter.
        let status = unsafe {
            call!(
                self.api,
                nvEncGetEncodeCaps(self.encoder, codec, &mut param, &mut value)
            )
        };
        self.check(status, "nvEncGetEncodeCaps")?;
        Ok(value)
    }

    fn last_error(&self, status: nv::NVENCSTATUS) -> String {
        last_error(self.api, self.encoder, status)
    }
}

impl<D: Device, M: Send + 'static> Drop for NvEncoder<D, M> {
    fn drop(&mut self) {
        self.pending.take();
        if let Some(t) = self.output.take() {
            let _ = t.join();
        }
        let api = self.api;
        for index in 0..self.slots.len() {
            self.unregister(index);
            let slot = &self.slots[index];
            if !slot.bitstream.is_null() {
                if let Some(f) = api.nvEncDestroyBitstreamBuffer {
                    // SAFETY: the buffer came from nvEncCreateBitstreamBuffer on this session, which
                    // is still open, and is destroyed only here. The output thread, which reads it,
                    // has been joined.
                    unsafe { f(self.encoder, slot.bitstream) };
                }
            }
            if !slot.event.is_null() {
                // SAFETY: plain data; zero is every reserved field's value.
                let mut params: nv::NV_ENC_EVENT_PARAMS = unsafe { std::mem::zeroed() };
                params.version = nv::NV_ENC_EVENT_PARAMS_VER;
                params.completionEvent = slot.event;
                if let Some(f) = api.nvEncUnregisterAsyncEvent {
                    // SAFETY: the session is open and `params` is live with its version set. The
                    // event was registered with this session (`add_slot` clears one that was
                    // refused) and is closed only below.
                    unsafe { f(self.encoder, &mut params) };
                }
                D::close_event(slot.event);
            }
        }
        if let Some(f) = api.nvEncDestroyEncoder {
            // SAFETY: the session is open until this call, and nothing uses it after: the output
            // thread has been joined, and `self` is going away.
            unsafe { f(self.encoder) };
        }
    }
}

/// The output thread: takes each frame out of the encoder, in order, gives its slot back, and hands
/// it on.
fn output_loop<D: Device, M: Send>(
    session: Session,
    pending: std_mpsc::Receiver<Pending<M>>,
    returned: std_mpsc::Sender<usize>,
    failed: Arc<Mutex<Option<String>>>,
    mut on_output: impl FnMut(Finished<M>),
) {
    let mut broken = false;
    while let Ok(p) = pending.recv() {
        let wait_at = Instant::now();
        let result = if broken {
            Err(CaptureError::Platform("an earlier frame failed".into()))
        } else {
            finish::<D, M>(session, &p)
        };
        let done = Instant::now();
        let encode_time = done.saturating_duration_since(p.submitted);
        match result {
            Ok((data, keyframe, completed, lock_retries)) => {
                let _ = returned.send(p.slot);
                on_output(Ok(Encoded {
                    data,
                    keyframe,
                    meta: p.meta,
                    encode_time,
                    timing: EncodeTiming {
                        before_slot: p.before_slot,
                        slot_taken: p.slot_taken,
                        submitted: p.submitted,
                        wait_at,
                        completed,
                        done,
                        lock_retries,
                    },
                }));
            }
            Err(e) => {
                *failed.lock().ignore_poison() = Some(e.to_string());
                if !broken {
                    let _ = returned.send(FAILED_SLOT);
                }
                broken = true;
                on_output(Err((p.meta, e)));
            }
        }
    }
}

/// Waits for one frame and copies its bitstream out.
fn finish<D: Device, M>(session: Session, p: &Pending<M>) -> Result<(Bytes, bool, Instant, u32)> {
    let Session { api, encoder } = session;
    let asynchronous = !p.event.is_null();
    if asynchronous && !D::wait_event(p.event, FRAME_TIMEOUT) {
        return Err(CaptureError::Platform(format!(
            "the encoder did not finish a frame in {} s",
            FRAME_TIMEOUT.as_secs()
        )));
    }
    let completed = Instant::now();
    let mut lock_retries = 0u32;
    let lock = loop {
        let mut lock = nv::NV_ENC_LOCK_BITSTREAM {
            version: nv::NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: p.bitstream,
            ..Default::default()
        };
        if asynchronous {
            lock.set_doNotWait(1);
        }
        // SAFETY: the session outlives this thread, which the encoder's drop joins before it closes
        // it. `lock` is live with its version set, and the bitstream buffer belongs to the slot
        // this frame holds.
        let status = unsafe { call!(api, nvEncLockBitstream(encoder, &mut lock)) };
        if status == nv::NVENCSTATUS::NV_ENC_SUCCESS {
            break lock;
        }
        if status == nv::NVENCSTATUS::NV_ENC_ERR_LOCK_BUSY {
            match lock_backoff(completed.elapsed(), lock_retries) {
                LockBackoff::GiveUp => {
                    return Err(CaptureError::Platform(format!(
                        "the encoder did not finish a frame in {} s",
                        FRAME_TIMEOUT.as_secs()
                    )));
                }
                LockBackoff::Now => {}
                LockBackoff::Yield => std::thread::yield_now(),
                LockBackoff::Sleep(d) => std::thread::sleep(d),
            }
            lock_retries += 1;
            continue;
        }
        return Err(CaptureError::Platform(format!(
            "nvEncLockBitstream: {}",
            last_error(api, encoder, status)
        )));
    };
    let data: &[u8] = if lock.bitstreamBufferPtr.is_null() || lock.bitstreamSizeInBytes == 0 {
        &[]
    } else {
        // SAFETY: the lock succeeded, so the pointer and size, neither null nor zero here, describe
        // the bitstream until nvEncUnlockBitstream below.
        unsafe {
            std::slice::from_raw_parts(
                lock.bitstreamBufferPtr as *const u8,
                lock.bitstreamSizeInBytes as usize,
            )
        }
    };
    let data = Bytes::copy_from_slice(data);
    let keyframe = lock.pictureType == nv::NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR;
    // SAFETY: the session is open and the buffer was locked above. `data` is a copy by now, so
    // nothing points into the buffer.
    let status = unsafe { call!(api, nvEncUnlockBitstream(encoder, p.bitstream)) };
    if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
        return Err(CaptureError::Platform(format!(
            "nvEncUnlockBitstream: {}",
            last_error(api, encoder, status)
        )));
    }
    Ok((data, keyframe, completed, lock_retries))
}

fn last_error(
    api: &nv::NV_ENCODE_API_FUNCTION_LIST,
    encoder: *mut c_void,
    status: nv::NVENCSTATUS,
) -> String {
    let detail = api
        .nvEncGetLastErrorString
        // SAFETY: the function takes only the session, which every caller still has open.
        .map(|f| unsafe { f(encoder) })
        .filter(|p| !p.is_null())
        // SAFETY: the pointer is not null, and the driver returns a NUL-terminated string that is
        // copied at once.
        .map(|p| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("NVENCSTATUS {} {detail}", status.0)
}

/// The codecs NVENC encodes on `device`, and the largest size for each.
pub(crate) fn probe<D: Device>(device: &D) -> Result<Vec<crate::caps::CodecSupport>> {
    let api = api()?;
    let mut session = nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
        version: nv::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        deviceType: D::DEVICE_TYPE,
        device: device.handle(),
        apiVersion: nv::NVENCAPI_VERSION,
        ..Default::default()
    };
    let mut encoder = ptr::null_mut();
    // SAFETY: both structures are live, and `session` carries its version. The device handle
    // belongs to `device`, which is borrowed past the end of the session.
    let status = unsafe { call!(api, nvEncOpenEncodeSessionEx(&mut session, &mut encoder)) };
    if status != nv::NVENCSTATUS::NV_ENC_SUCCESS {
        return Err(CaptureError::NoEncoder(format!(
            "NVENC session failed to open (NVENCSTATUS {})",
            status.0
        )));
    }
    let result = (|| {
        let mut count = 0u32;
        check(
            // SAFETY: the session opened above is open, and `count` is a live out parameter.
            unsafe { call!(api, nvEncGetEncodeGUIDCount(encoder, &mut count)) },
            "nvEncGetEncodeGUIDCount",
        )?;
        let mut guids = vec![nv::GUID::default(); count as usize];
        let mut n = 0u32;
        check(
            // SAFETY: the session is open, and `guids` has the `count` elements the call is told it
            // may write.
            unsafe {
                call!(
                    api,
                    nvEncGetEncodeGUIDs(encoder, guids.as_mut_ptr(), count, &mut n)
                )
            },
            "nvEncGetEncodeGUIDs",
        )?;
        guids.truncate(n as usize);
        let cap = |guid: nv::GUID, cap: nv::NV_ENC_CAPS| -> Result<i32> {
            let mut param = nv::NV_ENC_CAPS_PARAM {
                version: nv::NV_ENC_CAPS_PARAM_VER,
                capsToQuery: cap,
                ..Default::default()
            };
            let mut value = 0;
            check(
                // SAFETY: the session is open, `param` is live with its version set, and `value` is
                // a live out parameter.
                unsafe {
                    call!(
                        api,
                        nvEncGetEncodeCaps(encoder, guid, &mut param, &mut value)
                    )
                },
                "nvEncGetEncodeCaps",
            )?;
            Ok(value)
        };
        let mut out = Vec::new();
        for (codec, guid) in [
            (VideoCodec::H264, nv::NV_ENC_CODEC_H264_GUID),
            (VideoCodec::H265, nv::NV_ENC_CODEC_HEVC_GUID),
            (VideoCodec::Av1, nv::NV_ENC_CODEC_AV1_GUID),
        ] {
            if !guids.iter().any(|g| same_guid(g, &guid)) {
                continue;
            }
            let max_width = cap(guid, nv::NV_ENC_CAPS::NV_ENC_CAPS_WIDTH_MAX)?;
            let max_height = cap(guid, nv::NV_ENC_CAPS::NV_ENC_CAPS_HEIGHT_MAX)?;
            let repair = cap(
                guid,
                nv::NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION,
            )?;
            out.push(crate::caps::CodecSupport {
                codec,
                max_width: max_width.max(0) as u32,
                max_height: max_height.max(0) as u32,
                repair: repair > 0,
            });
        }
        Ok(out)
    })();
    // SAFETY: the session opened above is closed here, once, and nothing was submitted to it.
    // `result` holds no pointer into it.
    unsafe {
        if let Some(f) = api.nvEncDestroyEncoder {
            f(encoder);
        }
    }
    result
}

fn same_guid(a: &nv::GUID, b: &nv::GUID) -> bool {
    a.Data1 == b.Data1 && a.Data2 == b.Data2 && a.Data3 == b.Data3 && a.Data4 == b.Data4
}

/// Reference pictures kept when invalidation is on: how far back the encoder can reach for a
/// picture the browser has.
pub(crate) const DPB_FRAMES: u32 = 4;

/// CBR at `kbps` with a VBV of `vbv_frames` frames: every frame fits in about one frame time on the
/// wire.
fn apply_rate(
    config: &mut nv::NV_ENC_CONFIG,
    kbps: u32,
    fps: u32,
    vbv_frames: f64,
    fixed_qp: Option<u32>,
) {
    let bps = kbps.saturating_mul(1000);
    let rc = &mut config.rcParams;
    rc.rateControlMode = match fixed_qp {
        Some(qp) => {
            rc.constQP = nv::NV_ENC_QP {
                qpInterP: qp,
                qpInterB: qp,
                qpIntra: qp,
            };
            nv::NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CONSTQP
        }
        None => nv::NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR,
    };
    rc.averageBitRate = bps;
    rc.maxBitRate = bps;
    rc.vbvBufferSize = (f64::from(bps) / f64::from(fps.max(1)) * vbv_frames) as u32;
    rc.vbvInitialDelay = rc.vbvBufferSize;
}

/// The fixed quantizer for the Source quality.
pub(crate) fn source_qp(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::H264 | VideoCodec::H265 => 18,
        VideoCodec::Av1 => 72,
    }
}

/// BT.709 limited range, matching what the video processor writes.
fn set_vui_bt709(vui: &mut nv::NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = nv::NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = 0;
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = nv::NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui.transferCharacteristics =
        nv::NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    vui.colourMatrix = nv::NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// What the stand-in driver was asked to do, in order.
    #[derive(Debug, PartialEq)]
    enum Call {
        Rate { kbps: u32, keyframe_scale: u8 },
        Encode,
    }

    thread_local! {
        static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
        static REFUSE_NEXT_RATE: Cell<bool> = const { Cell::new(false) };
        static REFUSE_ABOVE_KBPS: Cell<u32> = const { Cell::new(u32::MAX) };
        /// Pictures copied into a slot.
        static COPIES: Cell<u32> = const { Cell::new(0) };
    }

    unsafe extern "C" fn map(
        _: *mut c_void,
        _: *mut nv::NV_ENC_MAP_INPUT_RESOURCE,
    ) -> nv::NVENCSTATUS {
        nv::NVENCSTATUS::NV_ENC_SUCCESS
    }

    unsafe extern "C" fn reconfigure(
        _: *mut c_void,
        params: *mut nv::NV_ENC_RECONFIGURE_PARAMS,
    ) -> nv::NVENCSTATUS {
        // SAFETY: the encoder passes parameters that point at its live config.
        let rc = unsafe { &(*(*params).reInitEncodeParams.encodeConfig).rcParams };
        CALLS.with_borrow_mut(|c| {
            c.push(Call::Rate {
                kbps: rc.averageBitRate / 1000,
                keyframe_scale: rc.lowDelayKeyFrameScale,
            })
        });
        if REFUSE_NEXT_RATE.take() || rc.averageBitRate / 1000 > REFUSE_ABOVE_KBPS.get() {
            nv::NVENCSTATUS::NV_ENC_ERR_INVALID_PARAM
        } else {
            nv::NVENCSTATUS::NV_ENC_SUCCESS
        }
    }

    unsafe extern "C" fn encode(_: *mut c_void, _: *mut nv::NV_ENC_PIC_PARAMS) -> nv::NVENCSTATUS {
        CALLS.with_borrow_mut(|c| c.push(Call::Encode));
        nv::NVENCSTATUS::NV_ENC_SUCCESS
    }

    struct NoDevice;

    impl Device for NoDevice {
        type Source = ();
        type Buffer = ();
        const DEVICE_TYPE: nv::NV_ENC_DEVICE_TYPE =
            nv::NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
        const RESOURCE_TYPE: nv::NV_ENC_INPUT_RESOURCE_TYPE =
            nv::NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        const ASYNC: bool = false;

        fn handle(&self) -> *mut c_void {
            ptr::null_mut()
        }
        fn buffer(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
        fn resource(_: &()) -> (*mut c_void, u32) {
            (ptr::null_mut(), 0)
        }
        fn copy(&self, _: &(), _: &()) -> Result<()> {
            COPIES.set(COPIES.get() + 1);
            Ok(())
        }
        fn output_thread_init(&self) -> Box<dyn FnOnce() + Send> {
            Box::new(|| {})
        }
        fn create_event() -> Result<*mut c_void> {
            Ok(ptr::null_mut())
        }
        fn close_event(_: *mut c_void) {}
        fn wait_event(_: *mut c_void, _: Duration) -> bool {
            true
        }
    }

    fn slot() -> Slot<()> {
        Slot {
            texture: (),
            registered: ptr::null_mut(),
            bitstream: ptr::null_mut(),
            event: ptr::null_mut(),
            mapped: ptr::null_mut(),
        }
    }

    /// An encoder running at `kbps` with larger keyframes, over the stand-in driver.
    fn encoder(kbps: u32) -> NvEncoder<NoDevice, ()> {
        let api = Box::leak(Box::new(nv::NV_ENCODE_API_FUNCTION_LIST {
            nvEncMapInputResource: Some(map),
            nvEncReconfigureEncoder: Some(reconfigure),
            nvEncEncodePicture: Some(encode),
            ..Default::default()
        }));
        let mut config: Box<nv::NV_ENC_CONFIG> = Box::default();
        apply_rate(&mut config, kbps, 60, 1.0, None);
        let mut init: Box<nv::NV_ENC_INITIALIZE_PARAMS> = Box::default();
        init.encodeConfig = &mut *config;
        let (returned_tx, returned) = std_mpsc::channel();
        CALLS.take();
        NvEncoder {
            api,
            encoder: ptr::null_mut(),
            device: NoDevice,
            init,
            config,
            fps: 60,
            vbv_frames: 1.0,
            keyframe_scale: 4,
            fixed_qp: None,
            can_invalidate: false,
            async_mode: false,
            slots: vec![slot()],
            free: Vec::new(),
            drawn: Drawn::Elsewhere,
            returned,
            returned_tx,
            pending: None,
            output: None,
            failed: Arc::default(),
            overrides: Overrides::default(),
            preset_settings: Settings::default(),
        }
    }

    fn rate(kbps: u32, keyframe_scale: u8) -> Call {
        Call::Rate {
            kbps,
            keyframe_scale,
        }
    }

    #[test]
    fn a_bitrate_change_with_a_keyframe_sizes_that_keyframe_and_stays() {
        let mut e = encoder(20_000);
        e.submit_to(0, Some(&()), 0, true, false, Some(5_000))
            .unwrap();
        assert_eq!(CALLS.take(), [rate(5_000, 4), Call::Encode, rate(5_000, 1)]);
        assert_eq!(e.bitrate_kbps(), 5_000);
    }

    #[test]
    fn a_refused_keyframe_budget_does_not_lose_the_bitrate_change() {
        let mut e = encoder(20_000);
        REFUSE_NEXT_RATE.set(true);
        e.submit_to(0, Some(&()), 0, false, true, Some(5_000))
            .unwrap();
        assert_eq!(CALLS.take(), [rate(5_000, 4), Call::Encode, rate(5_000, 1)]);
        assert_eq!(e.bitrate_kbps(), 5_000);
    }

    #[test]
    fn a_bitrate_above_the_codecs_limit_does_not_leave_the_old_one() {
        // With an ordinary frame and with a keyframe, whose larger budget is refused too.
        for keyframe in [false, true] {
            let mut e = encoder(500);
            REFUSE_ABOVE_KBPS.set(44_000);
            e.submit_to(0, Some(&()), 0, keyframe, false, Some(86_790))
                .unwrap();
            let kbps = e.bitrate_kbps();
            assert!((40_000..=44_000).contains(&kbps), "{keyframe}: {kbps}");
            assert_eq!(e.config.rcParams.lowDelayKeyFrameScale, 1);
        }
        REFUSE_ABOVE_KBPS.set(u32::MAX);
    }

    /// [`encoder`] with both slots free, and what it queues for the output thread.
    fn queueing_encoder() -> (NvEncoder<NoDevice, ()>, std_mpsc::Receiver<Pending<()>>) {
        let mut e = encoder(20_000);
        e.slots.push(slot());
        e.free = vec![1, 0];
        let (tx, rx) = std_mpsc::channel();
        e.pending = Some(tx);
        COPIES.set(0);
        (e, rx)
    }

    /// Submits, and returns the slot the frame went in through.
    fn submit(e: &mut NvEncoder<NoDevice, ()>, queued: &std_mpsc::Receiver<Pending<()>>) -> usize {
        e.submit(&(), 0, false, false, None, ()).unwrap();
        queued.try_recv().unwrap().slot
    }

    #[test]
    fn a_picture_drawn_into_a_slot_is_encoded_there() {
        let (mut e, queued) = queueing_encoder();
        assert!(e.input().unwrap().is_some());
        // A newer picture before the encode goes over the first one.
        let lent = e.drawn;
        assert!(e.input().unwrap().is_some());
        assert_eq!(e.drawn, lent);
        let first = submit(&mut e, &queued);
        assert_eq!(lent, Drawn::Lent(first));
        // The next picture goes into the other slot while the encoder reads this one.
        assert!(e.input().unwrap().is_some());
        assert_ne!(submit(&mut e, &queued), first);
        assert_eq!(COPIES.get(), 0);
    }

    #[test]
    fn a_repeat_encodes_the_slot_that_still_holds_the_picture() {
        let (mut e, queued) = queueing_encoder();
        assert!(e.input().unwrap().is_some());
        let first = submit(&mut e, &queued);
        // The output thread is done with it, now or while the repeat waits.
        e.returned_tx.send(first).unwrap();
        assert_eq!(submit(&mut e, &queued), first);
        assert_eq!(COPIES.get(), 0);
        assert_eq!(e.free.len(), 1);
    }

    #[test]
    fn with_every_slot_in_the_encoder_the_picture_is_copied_in() {
        let (mut e, queued) = queueing_encoder();
        assert!(e.input().unwrap().is_some());
        let first = submit(&mut e, &queued);
        assert!(e.input().unwrap().is_some());
        submit(&mut e, &queued);
        assert!(e.input().unwrap().is_none());
        e.returned_tx.send(first).unwrap();
        assert_eq!(submit(&mut e, &queued), first);
        assert_eq!(COPIES.get(), 1);
        // And so is a repeat of it, wherever slots have gone since.
        e.returned_tx.send(first).unwrap();
        submit(&mut e, &queued);
        assert_eq!(COPIES.get(), 2);
    }

    #[test]
    fn draining_does_not_wait_for_a_slot_on_loan() {
        let (mut e, queued) = queueing_encoder();
        assert!(e.input().unwrap().is_some());
        let first = submit(&mut e, &queued);
        assert!(e.input().unwrap().is_some());
        let lent = e.drawn;
        e.returned_tx.send(first).unwrap();
        e.drain().unwrap();
        assert_eq!(e.free, [first]);
        // The picture on loan survives the drain and is the next one encoded.
        assert_eq!(lent, Drawn::Lent(submit(&mut e, &queued)));
    }

    #[test]
    fn a_failed_frame_is_reported_when_drawing_the_next() {
        let (mut e, _queued) = queueing_encoder();
        *e.failed.lock().unwrap() = Some("the GPU hung".into());
        e.returned_tx.send(FAILED_SLOT).unwrap();
        let error = e.input().unwrap_err();
        assert_eq!(error.to_string(), "the GPU hung");
    }

    #[test]
    fn first_retry_is_immediate() {
        assert_eq!(lock_backoff(Duration::ZERO, 0), LockBackoff::Now);
        assert_eq!(lock_backoff(Duration::from_millis(3), 0), LockBackoff::Now);
    }

    #[test]
    fn yields_inside_the_spin_window() {
        let t = LOCK_SPIN_WINDOW - Duration::from_micros(1);
        assert_eq!(lock_backoff(t, 1), LockBackoff::Yield);
    }

    #[test]
    fn sleeps_after_the_spin_window() {
        assert_eq!(
            lock_backoff(LOCK_SPIN_WINDOW, 5),
            LockBackoff::Sleep(LOCK_SLEEP)
        );
        assert_eq!(
            lock_backoff(FRAME_TIMEOUT - Duration::from_millis(1), 100),
            LockBackoff::Sleep(LOCK_SLEEP)
        );
    }

    #[test]
    fn gives_up_at_the_frame_timeout() {
        assert_eq!(lock_backoff(FRAME_TIMEOUT, 0), LockBackoff::GiveUp);
        assert_eq!(
            lock_backoff(FRAME_TIMEOUT + Duration::from_secs(1), 9),
            LockBackoff::GiveUp
        );
    }
}
