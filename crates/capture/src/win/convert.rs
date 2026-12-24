//! BGRA desktop image -> NV12 at the stream size, on the GPU, using the D3D11 video processor.
//!
//! # Full-frame passes (GOAL-50 E5)
//!
//! Until GOAL-50 every frame cost three passes over a whole picture: the desktop image was copied
//! into a texture of ours, that copy converted, and the result copied into the encoder's input
//! texture. For a 2560x1440 desktop streamed at 1080p that is 53.57 MB read and written per frame.
//! The conversion is the only one that does anything, so the other two are gone where possible:
//!
//! - The conversion reads the duplicated desktop image itself, between acquiring and releasing it
//!   (24.08 MB per frame). The commands are flushed before the release, so the GPU has them before
//!   Windows gets the image back, as it had the copy's. A driver that refuses to read the image
//!   gets the copy back, for as long as this converter lives. Nothing needs the desktop image
//!   later: what an idle repeat encodes again is the converted picture.
//! - The conversion writes straight into the texture the encoder will read, when the encoder has
//!   one free (17.86 MB per frame; see [`super::encode::Encoder::input`]). That texture then holds
//!   the newest picture until a newer one is converted, so an idle repeat encodes it again. When
//!   none is free, the picture goes into [`Converter::output`] and is copied in as before.
//!
//! What the picture shows is unchanged. The pointer is not part of a duplicated image (the browser
//! draws it), the image is always 8-bit BGRA from `DuplicateOutput` (Windows converts an HDR
//! desktop), and a rotated display's image is unrotated either way.
//!
//! **Measurement switch:** `WS_G50_PASSES=old` (read once, see [`passes_old`]) restores the three
//! passes. The `dxgi` diagnostic line says for each image which passes were left out.

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0,
    D3D11_VIDEO_COLOR_RGBA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Texture2D, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use super::{Gpu, win_err};
use crate::layout::letterbox;
use crate::{CaptureError, Result};

/// Whether `WS_G50_PASSES=old` asked for the three full-frame passes from before GOAL-50 (see the
/// module docs). Read once per process.
pub(crate) fn passes_old() -> bool {
    static OLD: OnceLock<bool> = OnceLock::new();
    *OLD.get_or_init(|| {
        let old = crate::is_old(std::env::var("WS_G50_PASSES").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_PASSES old={old}");
        old
    })
}

pub(crate) struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    out_w: u32,
    out_h: u32,
    fps: u32,
    /// Where a picture goes when the encoder has no texture of its own to give for it.
    output: ID3D11Texture2D,
    input: Option<Input>,
    /// Convert the captured image itself rather than a copy of it. Cleared when the driver refuses.
    direct: bool,
}

/// Everything that depends on the captured image's size and format.
struct Input {
    desc: D3D11_TEXTURE2D_DESC,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// Our own copy of the desktop image, made the first time one is needed.
    copy: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    /// A view of each texture converted into so far: the converter's own and the encoder's slots,
    /// which live as long as the converter does.
    out_views: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

impl Input {
    /// Our copy of the desktop image and the view the processor reads it through. Only this view
    /// is worth keeping: one of the captured image itself would keep a duplication's surface alive
    /// after the duplication is gone.
    fn copy(
        &mut self,
        gpu: &Gpu,
        video_device: &ID3D11VideoDevice,
    ) -> Result<(ID3D11Texture2D, ID3D11VideoProcessorInputView)> {
        if let Some(copy) = &self.copy {
            return Ok(copy.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            ..self.desc
        };
        let mut texture = None;
        // SAFETY: the description and out pointer are valid for the call.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(win_err("CreateTexture2D desktop copy"))?;
        let texture = texture.ok_or(CaptureError::Platform("no copy texture".into()))?;
        let view = input_view(video_device, &self.enumerator, &texture)?;
        Ok(self.copy.insert((texture, view)).clone())
    }

    /// The view the processor writes `texture` through.
    fn out_view(
        &mut self,
        video_device: &ID3D11VideoDevice,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        if let Some((_, view)) = self.out_views.iter().find(|(t, _)| t == texture) {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        // SAFETY: the texture, enumerator, description and out pointer are valid for the call.
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                texture,
                &self.enumerator,
                &desc,
                Some(&mut view),
            )
        }
        .map_err(win_err("CreateVideoProcessorOutputView"))?;
        let view = view.ok_or(CaptureError::Platform("no output view".into()))?;
        self.out_views.push((texture.clone(), view.clone()));
        Ok(view)
    }
}

/// The view a processor from `enumerator` reads `texture` through.
fn input_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorInputView> {
    let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: 0,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: 0,
            },
        },
    };
    let mut view = None;
    // SAFETY: the texture, enumerator, description and out pointer are valid for the call.
    unsafe {
        video_device.CreateVideoProcessorInputView(texture, enumerator, &desc, Some(&mut view))
    }
    .map_err(win_err("CreateVideoProcessorInputView"))?;
    view.ok_or(CaptureError::Platform("no input view".into()))
}

/// Converts what `from` shows into `to`.
fn blt(
    context: &ID3D11VideoContext1,
    processor: &ID3D11VideoProcessor,
    from: &ID3D11VideoProcessorInputView,
    to: &ID3D11VideoProcessorOutputView,
) -> Result<()> {
    let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: true.into(),
        pInputSurface: ManuallyDrop::new(Some(from.clone())),
        ..Default::default()
    }];
    // SAFETY: the processor and views belong to this context's device and outlive the call, and the
    // stream names no past or future surfaces.
    let result = unsafe { context.VideoProcessorBlt(processor, to, 0, &streams) };
    // SAFETY: dropped only here, and not used after.
    unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
    result.map_err(win_err("VideoProcessorBlt"))
}

impl Converter {
    pub(crate) fn new(gpu: &Gpu, out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        let video_device: ID3D11VideoDevice =
            gpu.device.cast().map_err(win_err("ID3D11VideoDevice"))?;
        let video_context: ID3D11VideoContext1 = gpu
            .context
            .cast()
            .map_err(win_err("ID3D11VideoContext1 (needs Windows 10)"))?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output = None;
        // SAFETY: `desc` and `output` are live for the call, and no initial data is passed.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut output)) }
            .map_err(win_err("CreateTexture2D NV12"))?;
        Ok(Self {
            video_device,
            video_context,
            out_w,
            out_h,
            fps,
            output: output.ok_or(CaptureError::Platform("no NV12 texture".into()))?,
            input: None,
            direct: !passes_old(),
        })
    }

    /// The NV12 texture written by [`Self::convert`] without a target.
    pub(crate) fn output(&self) -> &ID3D11Texture2D {
        &self.output
    }

    /// Whether captured images are converted without copying them first (diagnostics).
    pub(crate) fn direct(&self) -> bool {
        self.direct
    }

    /// Converts `frame` into `target`, an NV12 texture of the stream size the encoder reads, or
    /// else into [`Self::output`]. `frame` may be released as soon as this returns.
    pub(crate) fn convert(
        &mut self,
        gpu: &Gpu,
        frame: &ID3D11Texture2D,
        target: Option<&ID3D11Texture2D>,
    ) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a live texture, filling a live local.
        unsafe { frame.GetDesc(&mut desc) };
        let stale = self.input.as_ref().is_none_or(|i| {
            i.desc.Width != desc.Width
                || i.desc.Height != desc.Height
                || i.desc.Format != desc.Format
        });
        if stale {
            self.input = Some(self.make_input(desc)?);
        }
        #[expect(clippy::expect_used, reason = "set above when there was none")]
        let input = self.input.as_mut().expect("input just created");
        let out_view = input.out_view(&self.video_device, target.unwrap_or(&self.output))?;

        let timer = gpu.timer.as_ref();
        if let Some(t) = timer {
            t.convert_start();
        }
        // The GPU has the image where the encoder reads it: nothing is left to do for the slot.
        let done = || {
            let Some(t) = timer else { return };
            t.converted();
            if target.is_some() {
                t.in_slot();
            }
        };
        if self.direct {
            if let Some(t) = timer {
                t.copied();
            }
            let converted = input_view(&self.video_device, &input.enumerator, frame)
                .and_then(|view| blt(&self.video_context, &input.processor, &view, &out_view));
            match converted {
                Ok(()) => {
                    done();
                    // The image goes back to Windows next: the GPU must have the work by then.
                    // SAFETY: no preconditions.
                    unsafe { gpu.context.Flush() };
                    return Ok(());
                }
                // The GPU was reset or removed, which says nothing about what the driver can do.
                Err(e) if gpu.lost() => return Err(e),
                Err(e) => {
                    tracing::info!("the driver can't convert the captured image in place: {e}");
                    ws_diag::diag!("convert_direct_refused", "error={e}");
                    self.direct = false;
                }
            }
        }
        let (copy, view) = input.copy(gpu, &self.video_device)?;
        // SAFETY: the copy was made with the frame's size and format, on the same device.
        unsafe { gpu.context.CopyResource(&copy, frame) };
        if let Some(t) = timer {
            t.copied();
        }
        blt(&self.video_context, &input.processor, &view, &out_view)?;
        done();
        if target.is_some() {
            // Copying into the encoder's texture did this; nothing else starts the GPU here.
            // SAFETY: no preconditions.
            unsafe { gpu.context.Flush() };
        }
        Ok(())
    }

    fn make_input(&self, frame_desc: D3D11_TEXTURE2D_DESC) -> Result<Input> {
        let (in_w, in_h) = (frame_desc.Width, frame_desc.Height);
        let rate = DXGI_RATIONAL {
            Numerator: self.fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: self.out_w,
            OutputHeight: self.out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let vd = &self.video_device;
        // SAFETY: `content` is live for the call, which copies it.
        let enumerator = unsafe { vd.CreateVideoProcessorEnumerator(&content) }
            .map_err(win_err("CreateVideoProcessorEnumerator"))?;
        // SAFETY: the enumerator was just made on this device, and index 0 is its first rate
        // conversion.
        let processor = unsafe { vd.CreateVideoProcessor(&enumerator, 0) }
            .map_err(win_err("CreateVideoProcessor"))?;

        let dest = letterbox(in_w, in_h, self.out_w, self.out_h);
        let to_rect = |l: u32, t: u32, r: u32, b: u32| RECT {
            left: l as i32,
            top: t as i32,
            right: r as i32,
            bottom: b as i32,
        };
        let vc = &self.video_context;
        // SAFETY: the processor was just made on this context's device and has the one stream 0
        // these calls set up. The rectangles and the color are borrowed for calls that copy them.
        unsafe {
            vc.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            vc.VideoProcessorSetStreamSourceRect(
                &processor,
                0,
                true,
                Some(&to_rect(0, 0, in_w, in_h)),
            );
            vc.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&to_rect(dest.left, dest.top, dest.right, dest.bottom)),
            );
            vc.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&to_rect(0, 0, self.out_w, self.out_h)),
            );
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            vc.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            vc.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
        }
        tracing::debug!(
            in_w,
            in_h,
            out_w = self.out_w,
            out_h = self.out_h,
            ?dest,
            "video processor ready"
        );

        Ok(Input {
            desc: frame_desc,
            enumerator,
            processor,
            copy: None,
            out_views: Vec::new(),
        })
    }
}
