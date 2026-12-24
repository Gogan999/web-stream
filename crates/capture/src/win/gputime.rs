//! GPU timestamps around the passes a frame goes through before the encoder, for the diagnostic
//! log.
//!
//! The times in the `frame` line are the CPU's: `event_ms` runs from the encode call to the
//! completion event, and can't say how much of that the GPU worked and how much the frame waited
//! for its turn. D3D11 timestamp queries can: they are written by the GPU as it reaches them. One
//! encoded frame in [`EVERY`] has them around the desktop copy, `VideoProcessorBlt` and the copy
//! into the encoder's slot, and comes out as a `gpu_time` line with the frame's index
//! (docs/dev/diagnostics.md). NVENC's own engine is out of their reach.
//!
//! Nothing here waits for the GPU or flushes: results are looked at once per encoded frame, and
//! left for the next one if they aren't there. The timer only exists while `WS_DIAG` is on.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_QUERY, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT,
    D3D11_QUERY_DESC, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Query,
};
use windows::core::Interface;
use ws_diag::diag;
use ws_proto::lock::IgnorePoison;
use ws_proto::{MicrosMono, mono_now};

use super::{Gpu, win_err};
use crate::{CaptureError, Result};

/// One encoded frame in this many is timed.
const EVERY: u32 = 10;
/// Timed frames that can be on the GPU at once. Results are there a frame or two later, so a
/// second set is already rarely needed; with none free the next frame is timed instead.
const SETS: usize = 3;

// The timestamps of one frame, in the order the GPU reaches them.
const COPY_START: usize = 0;
const COPY_END: usize = 1;
const BLT_END: usize = 2;
const SLOT_START: usize = 3;
const SLOT_END: usize = 4;
const POINTS: usize = 5;

/// Times the passes on one device; clones share it, as the converter and the encoder each issue a
/// part of a frame's work. All of it is called on the capture thread, so the lock is never waited
/// for.
#[derive(Clone)]
pub(crate) struct GpuTimer(Arc<Mutex<Inner>>);

struct Inner {
    context: ID3D11DeviceContext,
    free: Vec<Queries>,
    /// The timed image, converted but not in the encoder yet.
    converted: Option<Queries>,
    /// Set if that image was converted into the encoder's slot: just after its work was issued.
    in_slot: Option<MicrosMono>,
    /// Index of the frame going into the encoder.
    frame: u64,
    /// Frames since the last timed one.
    since: u32,
    /// Issued, oldest first.
    pending: VecDeque<Pending>,
}

/// One frame's queries. Timestamps only mean something inside a disjoint query, which also gives
/// their frequency. The convert and the slot copy have one each, because a frame can be held for
/// many milliseconds between the two.
struct Queries {
    convert: ID3D11Query,
    slot: ID3D11Query,
    at: [ID3D11Query; POINTS],
}

struct Pending {
    queries: Queries,
    frame: u64,
    /// Just before the slot copy was sent to the GPU, or with `in_slot` the convert.
    submitted: MicrosMono,
    /// The image was converted into the slot, so `submitted` is from then and not from when the
    /// frame went into the encoder, which can be a pacing interval later.
    in_slot: bool,
}

impl GpuTimer {
    /// `None` when diagnostics are off, or the device has no timestamp queries.
    pub(crate) fn new(gpu: &Gpu) -> Option<Self> {
        if !ws_diag::enabled() {
            return None;
        }
        let sets: Result<Vec<Queries>> = (0..SETS).map(|_| Queries::new(&gpu.device)).collect();
        match sets {
            Ok(free) => Some(Self(Arc::new(Mutex::new(Inner {
                context: gpu.context.clone(),
                free,
                converted: None,
                in_slot: None,
                frame: 0,
                since: 0,
                pending: VecDeque::new(),
            })))),
            Err(e) => {
                diag!("gpu_time", "unavailable={e}");
                None
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().ignore_poison()
    }

    /// The desktop copy comes next. From the time a frame is due to be timed every image is, until
    /// one is encoded: most images of a fast display are replaced before that.
    pub(crate) fn convert_start(&self) {
        let mut t = self.lock();
        // The frame this image is for is not in `since` yet: `next_frame` counts it later.
        if t.since < EVERY - 1 {
            return;
        }
        t.in_slot = None;
        if t.converted.is_none() {
            t.converted = t.free.pop();
        }
        if let Some(q) = &t.converted {
            // SAFETY: queries of the context's own device. Those of a replaced image start over,
            // which drops their results.
            unsafe {
                t.context.Begin(&q.convert);
                t.context.End(&q.at[COPY_START]);
            }
        }
    }

    /// The desktop copy was issued, or there is none; the Blt comes next.
    pub(crate) fn copied(&self) {
        let t = self.lock();
        if let Some(q) = &t.converted {
            // SAFETY: a query of the context's own device.
            unsafe { t.context.End(&q.at[COPY_END]) };
        }
    }

    /// The Blt was issued.
    pub(crate) fn converted(&self) {
        let t = self.lock();
        if let Some(q) = &t.converted {
            // SAFETY: queries of the context's own device; `convert` was begun in `convert_start`.
            unsafe {
                t.context.End(&q.at[BLT_END]);
                t.context.End(&q.convert);
            }
        }
    }

    /// The Blt went into the encoder's slot, so there is no copy into it: that has no length, and
    /// follows at once. The caller flushes the context right after.
    pub(crate) fn in_slot(&self) {
        let mut t = self.lock();
        let Some(q) = &t.converted else { return };
        // SAFETY: queries of the context's own device, each begun before it is ended.
        unsafe {
            t.context.Begin(&q.slot);
            t.context.End(&q.at[SLOT_START]);
            t.context.End(&q.at[SLOT_END]);
            t.context.End(&q.slot);
        }
        t.in_slot = Some(mono_now());
    }

    /// Frame `index` goes into the encoder next. If its image was not timed (a repeat, or none was
    /// due), its slot copy isn't either.
    pub(crate) fn next_frame(&self, index: u64) {
        let mut t = self.lock();
        t.frame = index;
        t.since = t.since.saturating_add(1);
        if let Some(submitted) = t.in_slot.take() {
            t.issued(submitted, true);
        }
    }

    /// The copy into the encoder's slot comes next.
    pub(crate) fn slot_start(&self) {
        let t = self.lock();
        if let Some(q) = &t.converted {
            // SAFETY: queries of the context's own device.
            unsafe {
                t.context.Begin(&q.slot);
                t.context.End(&q.at[SLOT_START]);
            }
        }
    }

    /// The copy into the slot was issued. The caller flushes the context right after, which is
    /// what sends these to the GPU.
    pub(crate) fn slot_end(&self) {
        let mut t = self.lock();
        let Some(queries) = &t.converted else {
            return;
        };
        // SAFETY: queries of the context's own device; `slot` was begun in `slot_start`.
        unsafe {
            t.context.End(&queries.at[SLOT_END]);
            t.context.End(&queries.slot);
        }
        t.issued(mono_now(), false);
    }

    /// Logs the timed frames the GPU is done with, without waiting for the others.
    pub(crate) fn read_back(&self) {
        let mut t = self.lock();
        while let Some(p) = t.pending.front() {
            match p.queries.read(&t.context) {
                Ok(None) => return,
                Ok(Some(raw)) => match raw.passes() {
                    Some(x) => diag!(
                        "gpu_time",
                        "idx={} work_us={:.1} wait_us={:.1} copy_us={:.1} blt_us={:.1} slot_us={:.1} slot_gpu_us={:.1} slot_cpu_us={} in_slot={}",
                        p.frame,
                        x.copy + x.blt + x.slot,
                        x.wait,
                        x.copy,
                        x.blt,
                        x.slot,
                        x.slot_at,
                        p.submitted,
                        p.in_slot,
                    ),
                    None => diag!("gpu_time", "idx={} disjoint=true", p.frame),
                },
                Err(e) => diag!("gpu_time", "idx={} error={e}", p.frame),
            }
            if let Some(p) = t.pending.pop_front() {
                t.free.push(p.queries);
            }
        }
    }
}

impl Inner {
    /// All queries of the timed image are issued, the slot's at `submitted`: the frame going into
    /// the encoder is the one they are of. `in_slot` as in [`Pending`].
    fn issued(&mut self, submitted: MicrosMono, in_slot: bool) {
        let Some(queries) = self.converted.take() else {
            return;
        };
        let frame = self.frame;
        self.pending.push_back(Pending {
            queries,
            frame,
            submitted,
            in_slot,
        });
        self.since = 0;
    }
}

impl Queries {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let at = || query(device, D3D11_QUERY_TIMESTAMP);
        Ok(Self {
            convert: query(device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            slot: query(device, D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            at: [at()?, at()?, at()?, at()?, at()?],
        })
    }

    /// The results, or `None` while the GPU has not got to the end of them.
    fn read(&self, context: &ID3D11DeviceContext) -> windows::core::Result<Option<Raw>> {
        // The last one issued first: while it isn't there, that is the only call made.
        let Some(slot) = data::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(context, &self.slot)? else {
            return Ok(None);
        };
        let Some(convert) = data::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(context, &self.convert)?
        else {
            return Ok(None);
        };
        let mut at = [0; POINTS];
        for (at, query) in at.iter_mut().zip(&self.at) {
            let Some(ticks) = data::<u64>(context, query)? else {
                return Ok(None);
            };
            *at = ticks;
        }
        Ok(Some(Raw {
            disjoint: convert.Disjoint.as_bool()
                || slot.Disjoint.as_bool()
                || convert.Frequency != slot.Frequency,
            frequency: slot.Frequency,
            at,
        }))
    }
}

fn query(device: &ID3D11Device, kind: D3D11_QUERY) -> Result<ID3D11Query> {
    let desc = D3D11_QUERY_DESC {
        Query: kind,
        MiscFlags: 0,
    };
    let mut query = None;
    // SAFETY: a valid description, and `query` outlives the call.
    unsafe { device.CreateQuery(&desc, Some(&mut query)) }
        .map_err(win_err("CreateQuery timestamp"))?;
    query.ok_or(CaptureError::Platform("no timestamp query".into()))
}

/// The result of `query`, or `None` if it isn't there yet. `T` is the type the query's kind gives.
///
/// Through the vtable because the wrapper's `Result` makes `S_FALSE` (not there yet) and `S_OK` the
/// same `Ok`.
fn data<T: Copy + Default>(
    context: &ID3D11DeviceContext,
    query: &ID3D11Query,
) -> windows::core::Result<Option<T>> {
    let mut value = T::default();
    // SAFETY: both pointers are live COM objects of one device, an ID3D11Query is an
    // ID3D11Asynchronous, and at most `size_of::<T>()` bytes go into `value`, which D3D11 checks
    // against the query's kind.
    let status = unsafe {
        (Interface::vtable(context).GetData)(
            context.as_raw(),
            query.as_raw(),
            (&raw mut value).cast(),
            size_of::<T>() as u32,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
        )
    };
    if status == S_OK {
        return Ok(Some(value));
    }
    status.ok().map(|()| None)
}

/// One frame's timestamps as the GPU wrote them.
struct Raw {
    /// The clock changed or stopped on the way, so they can't be compared.
    disjoint: bool,
    /// Ticks per second.
    frequency: u64,
    at: [u64; POINTS],
}

/// Where a frame's time went on the GPU, in microseconds.
#[derive(Debug, PartialEq)]
struct Passes {
    copy: f64,
    blt: f64,
    /// Between the end of the Blt and the start of the slot copy.
    wait: f64,
    slot: f64,
    /// When the slot copy started, on the GPU's own clock.
    slot_at: f64,
}

impl Raw {
    /// `None` when the timestamps can't be trusted.
    fn passes(&self) -> Option<Passes> {
        if self.disjoint || self.frequency == 0 || !self.at.is_sorted() {
            return None;
        }
        let us = |ticks: u64| ticks as f64 * 1e6 / self.frequency as f64;
        let between = |from: usize, to: usize| us(self.at[to] - self.at[from]);
        Some(Passes {
            copy: between(COPY_START, COPY_END),
            blt: between(COPY_END, BLT_END),
            wait: between(BLT_END, SLOT_START),
            slot: between(SLOT_START, SLOT_END),
            slot_at: us(self.at[SLOT_START]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: Raw = Raw {
        disjoint: false,
        frequency: 10_000_000,
        at: [1_000, 3_000, 8_000, 28_000, 29_000],
    };

    #[test]
    fn ticks_become_passes_and_the_wait_between_them() {
        assert_eq!(
            RAW.passes(),
            Some(Passes {
                copy: 200.0,
                blt: 500.0,
                wait: 2_000.0,
                slot: 100.0,
                slot_at: 2_800.0,
            })
        );
    }

    #[test]
    fn timestamps_that_cannot_be_compared_are_dropped() {
        let clock_changed = Raw {
            disjoint: true,
            ..RAW
        };
        assert_eq!(clock_changed.passes(), None);
        let no_clock = Raw {
            frequency: 0,
            ..RAW
        };
        assert_eq!(no_clock.passes(), None);
        let backwards = Raw {
            at: [1_000, 3_000, 2_000, 28_000, 29_000],
            ..RAW
        };
        assert_eq!(backwards.passes(), None);
    }
}
