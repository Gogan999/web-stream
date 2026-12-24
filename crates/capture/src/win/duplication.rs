//! DXGI Desktop Duplication for one output.

use std::time::Duration;

use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_UNSUPPORTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::core::Interface;

use super::{Gpu, win_err};
use crate::{CaptureError, Result};

/// Tries after the first for a duplication DXGI refuses for a moment.
const RETRIES: u32 = 5;
const RETRY_WAIT: Duration = Duration::from_millis(60);

pub(crate) enum Acquired {
    /// The desktop image changed.
    Frame(ID3D11Texture2D, u32),
    /// Timed out, or only the pointer moved.
    Nothing,
    /// The duplication is gone; create a new one.
    Lost,
}

pub(crate) struct Duplicator {
    dup: IDXGIOutputDuplication,
    holding: bool,
}

impl Duplicator {
    pub(crate) fn new(output: &IDXGIOutput1, gpu: &Gpu) -> Result<Self> {
        let mut tries = 0;
        let dup = loop {
            // SAFETY: both objects are live, and the duplication takes its own reference to the
            // device.
            match unsafe { output.DuplicateOutput(&gpu.device) } {
                Err(e)
                    if tries < RETRIES
                        && (e.code() == E_INVALIDARG
                            || e.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE) =>
                {
                    tries += 1;
                    std::thread::sleep(RETRY_WAIT);
                }
                other => break other,
            }
        }
        .map_err(|e| {
            let hint = match e.code() {
                E_ACCESSDENIED => {
                    " (the lock screen or a UAC prompt is showing; only the host service can capture those)"
                }
                DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
                    " (too many apps are duplicating this output)"
                }
                DXGI_ERROR_UNSUPPORTED => " (driver or adapter does not support duplication)",
                _ => "",
            };
            CaptureError::Platform(format!("DuplicateOutput: {e}{hint}"))
        })?;
        Ok(Self {
            dup,
            holding: false,
        })
    }

    /// Waits up to `timeout_ms` for a new desktop image.
    pub(crate) fn acquire(&mut self, timeout_ms: u32) -> Result<Acquired> {
        self.release();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: `release` above handed the last frame back, as the next acquire needs, and `info`
        // and `resource` are live out parameters.
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::Nothing),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Ok(Acquired::Lost),
            Err(e) => return Err(win_err("AcquireNextFrame")(e)),
        }
        self.holding = true;
        if info.LastPresentTime == 0 {
            return Ok(Acquired::Nothing);
        }
        let texture = resource
            .ok_or(CaptureError::Platform(
                "AcquireNextFrame returned no resource".into(),
            ))?
            .cast::<ID3D11Texture2D>()
            .map_err(win_err("desktop resource as texture"))?;
        Ok(Acquired::Frame(texture, info.AccumulatedFrames))
    }

    /// Hands the frame back to DWM.
    pub(crate) fn release(&mut self) {
        if std::mem::take(&mut self.holding) {
            // SAFETY: `holding` was set, so a frame is acquired and not yet released; taking the
            // flag makes this its only release.
            let _ = unsafe { self.dup.ReleaseFrame() };
        }
    }
}

impl Drop for Duplicator {
    fn drop(&mut self) {
        self.release();
    }
}
