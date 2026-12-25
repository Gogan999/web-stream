//! The converter and NVENC encoder of the capture pipeline, fed from memory instead of the desktop,
//! for `examples/quality.rs`.

use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use bytes::Bytes;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use ws_nvenc_sys as nv;
use ws_proto::{VideoCodec, VideoConfig};

use super::encode::nv12_texture;
use super::nvenc::{D3d, NvEncoder};
use super::{Gpu, win_err};
use crate::experiment::{Overrides, Settings};
use crate::{CaptureError, Result};

/// The first NVIDIA adapter, set up as the capture thread sets itself up.
pub struct Harness {
    gpu: Gpu,
    pub adapter: String,
}

impl Harness {
    pub fn new() -> Result<Self> {
        super::init_process();
        // SAFETY: the pseudo handle of the calling thread is always valid.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        super::enter_mmcss();
        // SAFETY: no preconditions.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(win_err("CreateDXGIFactory1"))?;
        for index in 0.. {
            // SAFETY: the factory is live.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
                break;
            };
            // SAFETY: the adapter is live.
            let desc = unsafe { adapter.GetDesc1() }.map_err(win_err("GetDesc1"))?;
            if desc.VendorId == super::NVIDIA {
                return Ok(Self {
                    gpu: Gpu::new(&adapter)?,
                    adapter: super::display::adapter_name(&desc.Description),
                });
            }
        }
        Err(CaptureError::NoEncoder("no NVIDIA adapter".into()))
    }

    fn texture(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        usage: D3D11_USAGE,
        bind: u32,
        cpu: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: the description and out pointer are valid for the call.
        unsafe {
            self.gpu
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
        }
        .map_err(win_err("CreateTexture2D"))?;
        texture.ok_or(CaptureError::Platform("no texture".into()))
    }

    /// The pipeline's converter, from BGRA of `input` size to NV12 of `output` size.
    pub fn converter(
        &self,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
    ) -> Result<Converter<'_>> {
        let bgra = self.texture(
            input.0,
            input.1,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            0,
        )?;
        let staging = self.texture(
            output.0,
            output.1,
            DXGI_FORMAT_NV12,
            D3D11_USAGE_STAGING,
            0,
            D3D11_CPU_ACCESS_READ.0 as u32,
        )?;
        Ok(Converter {
            harness: self,
            inner: super::convert::Converter::new(&self.gpu, output.0, output.1, fps)?,
            bgra,
            staging,
            input,
            output,
        })
    }

    /// The pipeline's NVENC encoder for `cfg`, with `overrides`.
    pub fn session(&self, cfg: &VideoConfig, overrides: Overrides) -> Result<Session<'_>> {
        let (tx, packets) = std_mpsc::channel();
        let encoder = NvEncoder::with_overrides(
            D3d::new(&self.gpu),
            cfg,
            (cfg.width, cfg.height),
            overrides,
            move |finished| {
                let packet = match finished {
                    Ok(e) => Ok(Packet {
                        latency: e.timing.done.duration_since(e.timing.before_slot),
                        data: e.data,
                        keyframe: e.keyframe,
                    }),
                    Err((_, e)) => Err(e),
                };
                let _ = tx.send(packet);
            },
        )?;
        let staging = self.texture(
            cfg.width,
            cfg.height,
            DXGI_FORMAT_NV12,
            D3D11_USAGE_STAGING,
            0,
            D3D11_CPU_ACCESS_WRITE.0 as u32,
        )?;
        Ok(Session {
            harness: self,
            encoder,
            packets,
            staging,
            input: nv12_texture(&self.gpu.device, cfg.width, cfg.height)?,
            size: (cfg.width, cfg.height),
            codec: cfg.codec,
            frames: 0,
        })
    }
}

pub struct Converter<'a> {
    harness: &'a Harness,
    inner: super::convert::Converter,
    bgra: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    input: (u32, u32),
    output: (u32, u32),
}

impl Converter<'_> {
    /// Converts one tightly packed BGRA image; returns tightly packed NV12.
    pub fn convert(&mut self, bgra: &[u8]) -> Result<Vec<u8>> {
        let (in_w, in_h) = self.input;
        assert_eq!(bgra.len(), in_w as usize * in_h as usize * 4);
        let gpu = &self.harness.gpu;
        // SAFETY: `bgra` holds `in_h` rows of `in_w * 4` bytes, the size of the texture.
        unsafe {
            gpu.context
                .UpdateSubresource(&self.bgra, 0, None, bgra.as_ptr().cast(), in_w * 4, 0);
        }
        self.inner.convert(gpu, &self.bgra, None)?;
        // SAFETY: same size and format.
        unsafe {
            gpu.context.CopyResource(&self.staging, self.inner.output());
        }
        let (width, height) = (self.output.0 as usize, self.output.1 as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture with CPU read access, unmapped below.
        unsafe {
            gpu.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(win_err("Map NV12"))?;
        let mut out = Vec::with_capacity(width * height * 3 / 2);
        for row in 0..height * 3 / 2 {
            // SAFETY: a mapped NV12 texture is `height * 3 / 2` rows of `RowPitch` bytes, each at
            // least `width` long.
            out.extend_from_slice(unsafe {
                std::slice::from_raw_parts(
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize),
                    width,
                )
            });
        }
        // SAFETY: mapped above.
        unsafe { gpu.context.Unmap(&self.staging, 0) };
        Ok(out)
    }
}

/// One encoded frame.
pub struct Packet {
    pub data: Bytes,
    pub keyframe: bool,
    /// From asking for an encoder slot to the bitstream being copied out.
    pub latency: Duration,
}

/// Encoder capabilities that bear on the experiments.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub temporal_aq: bool,
    pub ten_bit: bool,
    pub multiple_ref_frames: i32,
    pub ref_invalidation: bool,
    pub dynamic_bitrate: bool,
    pub custom_vbv: bool,
    pub lookahead: bool,
    pub async_encode: bool,
    pub max_b_frames: i32,
    /// A bit per `NV_ENC_PARAMS_RC_MODE`.
    pub rate_control_modes: i32,
}

pub struct Session<'a> {
    harness: &'a Harness,
    encoder: NvEncoder<()>,
    packets: std_mpsc::Receiver<Result<Packet>>,
    staging: ID3D11Texture2D,
    input: ID3D11Texture2D,
    size: (u32, u32),
    codec: VideoCodec,
    frames: u64,
}

impl Session<'_> {
    /// Queues one tightly packed NV12 frame; the first is an IDR.
    pub fn submit(&mut self, nv12: &[u8]) -> Result<()> {
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        assert_eq!(nv12.len(), width * height * 3 / 2);
        let context = &self.harness.gpu.context;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a staging texture with CPU write access, unmapped below.
        unsafe { context.Map(&self.staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped)) }
            .map_err(win_err("Map NV12"))?;
        for (row, line) in nv12.chunks_exact(width).enumerate() {
            // SAFETY: a mapped NV12 texture is `height * 3 / 2` rows of `RowPitch` bytes, each at
            // least `width` long.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    line.as_ptr(),
                    mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize),
                    width,
                );
            }
        }
        // SAFETY: mapped above; both textures have the same size and format.
        unsafe {
            context.Unmap(&self.staging, 0);
            context.CopyResource(&self.input, &self.staging);
        }
        let index = self.frames;
        self.frames += 1;
        self.encoder
            .submit(&self.input, index, index == 0, false, None, ())
    }

    /// Changes the bitrate as the pipeline does, with a frame (here a repeat of the last picture),
    /// and returns the one the encoder runs at then. Waits for the frame.
    pub fn change_bitrate(&mut self, kbps: u32, keyframe: bool) -> Result<u32> {
        let index = self.frames;
        self.frames += 1;
        self.encoder
            .submit(&self.input, index, keyframe, false, Some(kbps), ())?;
        self.finish()?;
        Ok(self.encoder.bitrate_kbps())
    }

    /// Waits for every frame and returns them in order.
    pub fn finish(&mut self) -> Result<Vec<Packet>> {
        self.encoder.drain()?;
        let timeout = Duration::from_secs(5);
        (0..std::mem::take(&mut self.frames))
            .map(|_| {
                self.packets
                    .recv_timeout(timeout)
                    .map_err(|_| CaptureError::Platform("a frame never came out".into()))?
            })
            .collect()
    }

    /// What the preset returned, and what the encoder was initialized with.
    pub fn settings(&self) -> (Settings, Settings) {
        self.encoder.settings(self.codec)
    }

    pub fn caps(&self) -> Result<Caps> {
        use nv::NV_ENC_CAPS as C;
        let cap = |c| self.encoder.capability(self.codec, c);
        Ok(Caps {
            temporal_aq: cap(C::NV_ENC_CAPS_SUPPORT_TEMPORAL_AQ)? > 0,
            ten_bit: cap(C::NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)? > 0,
            multiple_ref_frames: cap(C::NV_ENC_CAPS_SUPPORT_MULTIPLE_REF_FRAMES)?,
            ref_invalidation: cap(C::NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION)? > 0,
            dynamic_bitrate: cap(C::NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE)? > 0,
            custom_vbv: cap(C::NV_ENC_CAPS_SUPPORT_CUSTOM_VBV_BUF_SIZE)? > 0,
            lookahead: cap(C::NV_ENC_CAPS_SUPPORT_LOOKAHEAD)? > 0,
            async_encode: cap(C::NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT)? > 0,
            max_b_frames: cap(C::NV_ENC_CAPS_NUM_MAX_BFRAMES)?,
            rate_control_modes: cap(C::NV_ENC_CAPS_SUPPORTED_RATECONTROL_MODES)?,
        })
    }
}
