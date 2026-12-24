//! DXGI Desktop Duplication for one output.

use std::time::Duration;

use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::{HRESULT, Interface};

use super::{Gpu, recover, win_err};
use crate::{CaptureError, Result};

/// Tries after the first for a duplication DXGI refuses for a moment. With the growing waits of
/// [`recover::retry_wait`] they span 355 ms.
const RETRIES: u32 = 7;
/// The tries and the fixed wait between them with `WS_G50_RECOVER=old`, 300 ms in all.
const OLD_RETRIES: u32 = 5;
const OLD_RETRY_WAIT: Duration = Duration::from_millis(60);

/// Who tries again when DXGI refuses a duplication for a moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    /// [`Duplicator::new`], before it returns.
    Here,
    /// The caller, which also looks the display up again: while a mode changes, the output it was
    /// given can be out of date, and asking the same one again doesn't help.
    Caller,
}

impl Retry {
    /// How long to wait before the next try after `failed` of them; `None` returns the error.
    fn wait(self, failed: u32) -> Option<Duration> {
        if recover::old() {
            return (failed <= OLD_RETRIES).then_some(OLD_RETRY_WAIT);
        }
        (self == Self::Here && failed <= RETRIES).then(|| recover::retry_wait(failed))
    }
}

/// Whether an error of `DuplicateOutput` is one that passes, as while a mode changes.
fn refused_for_now(code: HRESULT) -> bool {
    code == E_INVALIDARG || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
}

/// Whether an error of `AcquireNextFrame` means the desktop went away rather than that something
/// broke. `DXGI_ERROR_ACCESS_LOST` is the documented one; the others are what Windows calls a
/// desktop this thread may not see and a session that was switched away from.
fn desktop_gone(code: HRESULT) -> bool {
    code == DXGI_ERROR_ACCESS_LOST
        || (!recover::old() && (code == E_ACCESSDENIED || code == DXGI_ERROR_SESSION_DISCONNECTED))
}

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
    pub(crate) fn new(output: &IDXGIOutput1, gpu: &Gpu, retry: Retry) -> Result<Self> {
        let mut failed = 0;
        let dup = loop {
            // SAFETY: the output and device are live.
            match unsafe { output.DuplicateOutput(&gpu.device) } {
                Err(e) if refused_for_now(e.code()) => {
                    failed += 1;
                    let Some(wait) = retry.wait(failed) else {
                        break Err(e);
                    };
                    std::thread::sleep(wait);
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
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquired::Nothing),
            Err(e) if desktop_gone(e.code()) => return Ok(Acquired::Lost),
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
            let _ = unsafe { self.dup.ReleaseFrame() };
        }
    }
}

impl Drop for Duplicator {
    fn drop(&mut self) {
        self.release();
    }
}
