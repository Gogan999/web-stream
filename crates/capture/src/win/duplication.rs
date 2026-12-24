//! DXGI Desktop Duplication for one output.

use std::time::Duration;

use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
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
    Frame {
        texture: ID3D11Texture2D,
        /// Desktop updates folded into it.
        accumulated: u32,
        /// How long ago DWM presented it (GOAL-50 A7); only read while diagnostics are on.
        present_ms: Option<f64>,
    },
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
            // SAFETY: both objects are live, and the duplication takes its own reference to the
            // device.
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
        // SAFETY: `release` above handed the last frame back, as the next acquire needs, and `info`
        // and `resource` are live out parameters.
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
        // Before anything else, so it ends where the wait did.
        let present_ms = ws_diag::enabled().then(|| since_present_ms(info.LastPresentTime));
        let texture = resource
            .ok_or(CaptureError::Platform(
                "AcquireNextFrame returned no resource".into(),
            ))?
            .cast::<ID3D11Texture2D>()
            .map_err(win_err("desktop resource as texture"))?;
        Ok(Acquired::Frame {
            texture,
            accumulated: info.AccumulatedFrames,
            present_ms,
        })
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

/// Milliseconds from `present`, a `LastPresentTime`, to now. That is a `QueryPerformanceCounter`
/// reading, and an `Instant` can't be made from one.
fn since_present_ms(present: i64) -> f64 {
    let (mut now, mut frequency) = (0, 0);
    // SAFETY: each writes the i64 it is given; neither fails on any Windows that runs this.
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    ticks_ms(present, now, frequency)
}

/// Milliseconds between two counter readings, at `frequency` counts a second.
fn ticks_ms(from: i64, to: i64, frequency: i64) -> f64 {
    to.wrapping_sub(from) as f64 * 1000.0 / frequency.max(1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_readings_become_milliseconds() {
        assert_eq!(ticks_ms(1_000, 65_600, 10_000_000), 6.46);
        assert_eq!(ticks_ms(5, 5, 10_000_000), 0.0);
    }

    #[test]
    fn a_present_is_measured_against_the_same_counter() {
        let mut now = 0;
        // SAFETY: writes the i64 it is given.
        unsafe { QueryPerformanceCounter(&mut now) }.unwrap();
        let ms = since_present_ms(now);
        assert!((0.0..1_000.0).contains(&ms), "{ms}");
    }
}
