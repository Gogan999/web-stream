//! The capture thread: duplicate -> convert -> queue for encoding, newest image wins.
//!
//! Opening logs each step to the diagnostic log as an `open_step` line (`step=` find, device,
//! converter, probe, encoder, duplication, done; `ms=` the step, `total_ms=` since the open
//! began), so a slow time to first frame can be split into its parts (GOAL-50 A8). An encoder
//! rebuilt on its own has no find or duplication step.
//!
//! What happens when the desktop or the encoder is lost is in [`super::recover`], and how a frame
//! crosses the GPU in as few passes as possible in [`super::convert`].

use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use windows::Win32::Foundation::LUID;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use ws_diag::diag;
use ws_proto::{DisplayId, EncodedFrame, SendBacklog, VideoConfig, VideoQuality, mono_now};

use super::convert::Converter;
use super::display::{self, Output};
use super::duplication::{Acquired, Duplicator, Retry};
use super::encode::Encoder;
use super::gputime::GpuTimer;
use super::nvenc::DPB_FRAMES;
use super::recover::{self, Faults, Forced, Next, Rebuild, Reopen};
use super::{Gpu, init_process};
use crate::caps::EncoderBackend;
use crate::pacing::{Backpressure, BitrateGate, EncodeJob, Scheduler, Wake};
use crate::session::{
    Command, FrameMeta, HOLD_POLL_MS, MAX_INVALIDATE, PipelineHandle, Report, deliver,
};
use crate::{CaptureError, Result, Tally};

/// Starts capturing `display` on a new capture thread.
pub(crate) fn start(
    display: DisplayId,
    config: VideoConfig,
    max: (u32, u32),
    frames: mpsc::Sender<EncodedFrame>,
    backlog: SendBacklog,
    tally: Tally,
) -> Result<PipelineHandle> {
    let mut steps = OpenSteps::new("start");
    init_process();
    let _ = mono_now();
    PipelineHandle::spawn(move |cmd_rx, ready_tx| {
        // SAFETY: the pseudo handle of the calling thread is always valid and needs no closing.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        super::enter_mmcss();
        ws_desktop::follow_input_desktop();
        steps.step("thread", "");
        let opened = Session::open(display, config, max, frames, backlog, tally, &mut steps);
        let mut session = match opened {
            Ok(s) => {
                let _ = ready_tx.send(Ok(()));
                s
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        if let Err(e) = session.run(&cmd_rx) {
            tracing::error!("capture pipeline stopped: {e}");
        }
    })
}

/// Times the steps of opening a pipeline, for the diagnostic log.
struct OpenSteps {
    /// Why the pipeline is opening: `start`, or `rebuild` when the encoder is rebuilt (after an
    /// error, a resize it could not do in place, or a switch to a display on another GPU).
    why: &'static str,
    started: Instant,
    last: Instant,
}

impl OpenSteps {
    fn new(why: &'static str) -> Self {
        let now = Instant::now();
        Self {
            why,
            started: now,
            last: now,
        }
    }

    /// Logs the step that just finished; `extra` is appended as more `key=value` fields.
    fn step(&mut self, step: &str, extra: &str) {
        let now = Instant::now();
        diag!(
            "open_step",
            "step={step} ms={:.2} total_ms={:.2} why={}{}{extra}",
            (now - self.last).as_secs_f64() * 1000.0,
            (now - self.started).as_secs_f64() * 1000.0,
            self.why,
            if extra.is_empty() { "" } else { " " }
        );
        self.last = now;
    }
}

/// GPU objects for one adapter.
struct Encode {
    encoder: Encoder<FrameMeta>,
    converter: Converter,
    gpu: Gpu,
    luid: LUID,
}

impl Encode {
    fn open(
        output: &Output,
        config: &VideoConfig,
        max: (u32, u32),
        frames: &mpsc::Sender<EncodedFrame>,
        reports: &std_mpsc::Sender<Report>,
        steps: &mut OpenSteps,
    ) -> Result<Self> {
        let mut gpu = Gpu::new(&output.adapter)?;
        gpu.timer = GpuTimer::new(&gpu);
        steps.step("device", "");
        let converter = Converter::new(&gpu, config.width, config.height, config.fps)?;
        steps.step("converter", "");
        let adapter = super::luid_key(output.adapter_luid);
        let encoders = crate::encoders_on(adapter);
        steps.step("probe", "");
        let backends = crate::caps::backends_on(
            encoders,
            &output.adapter_name,
            config.codec,
            config.width,
            config.height,
            if output.adapter_vendor == super::NVIDIA {
                &[EncoderBackend::Nvenc, EncoderBackend::MediaFoundation]
            } else {
                &[EncoderBackend::MediaFoundation]
            },
        );
        let mut errors = Vec::new();
        let mut transient = false;
        for backend in backends {
            let on_output = deliver(frames.clone(), reports.clone());
            match Encoder::open(backend, &gpu, config, max, on_output) {
                Ok(encoder) => {
                    crate::encoder_opened(adapter);
                    steps.step(
                        "encoder",
                        &format!("backend={}", backend.name().replace(' ', "_")),
                    );
                    return Ok(Self {
                        encoder,
                        converter,
                        gpu,
                        luid: output.adapter_luid,
                    });
                }
                Err(e) => {
                    tracing::debug!(backend = backend.name(), "encoder did not open: {e}");
                    transient |= !matches!(e, CaptureError::NoEncoder(_));
                    errors.push(format!("{}: {e}", backend.name()));
                }
            }
        }
        if !errors.is_empty() {
            // An encoder was tried and none started: the probe may be out of date (a driver
            // update, or a GPU that was not ready when it ran), so the next open probes again
            // (once per GPU until an encoder opens on it). An empty list means the probe found
            // nothing for this codec, which is no sign of that.
            crate::encoder_open_failed(adapter);
        }
        let message = if errors.is_empty() {
            format!(
                "no hardware encoder on {} produces {:?} at {}x{}",
                output.adapter_name, config.codec, config.width, config.height
            )
        } else {
            format!(
                "display {:?} on {}: {}",
                output.info.id,
                output.adapter_name,
                errors.join("; ")
            )
        };
        Err(if transient {
            CaptureError::Platform(message)
        } else {
            CaptureError::NoEncoder(message)
        })
    }
}

/// A recovery under way, timed for the diagnostic log.
struct Recovery {
    /// `lost`, `forced` or `fault`.
    why: &'static str,
    since: Instant,
    /// How long it took until duplication was open again.
    reopened: Option<Duration>,
}

impl Recovery {
    fn new(why: &'static str) -> Self {
        Self {
            why,
            since: Instant::now(),
            reopened: None,
        }
    }
}

struct Session {
    dup: Option<Duplicator>,
    /// From the encoder's output thread.
    reports: std_mpsc::Receiver<Report>,
    reports_tx: std_mpsc::Sender<Report>,
    enc: Encode,
    display: DisplayId,
    config: VideoConfig,
    /// The largest size the encoder can be resized to in place.
    max: (u32, u32),
    frames: mpsc::Sender<EncodedFrame>,
    sched: Scheduler,
    /// Bitrate changes waiting to reach the encoder.
    bitrate: BitrateGate,
    backlog: SendBacklog,
    tally: Tally,
    backpressure: Backpressure,
    frame_index: u64,
    /// The next frame must not reference frames from this index on.
    recovers_from: Option<u64>,
    /// Every reference the encoder kept was invalidated.
    intra_next: bool,
    /// Recent GPU/encoder rebuilds, to give up on a persistently broken device instead of looping.
    faults: Faults,
    /// The encoder is broken or has the wrong size, but could not be rebuilt yet, as a rule because
    /// the display was not listed: the next [`Self::switch_to`] that finds its display opens a new
    /// one, and until then nothing may use this one. Never set with `WS_G50_RECOVER=old`.
    rebuild_next: bool,
    /// Tries to reopen duplication since it last delivered an image, for the wait before the next.
    tries: u32,
    /// From losing the desktop or the encoder until the next image.
    recovery: Option<Recovery>,
    force_lost: Forced,
    force_fault: Forced,
    /// When Desktop Duplication last delivered an image (diagnostics).
    last_dxgi: Option<Instant>,
}

impl Session {
    fn open(
        id: DisplayId,
        config: VideoConfig,
        max: (u32, u32),
        frames: mpsc::Sender<EncodedFrame>,
        backlog: SendBacklog,
        tally: Tally,
        steps: &mut OpenSteps,
    ) -> Result<Self> {
        let output = display::find(id)?;
        steps.step("find", "");
        let max = (max.0.max(config.width), max.1.max(config.height));
        let (reports_tx, reports) = std_mpsc::channel();
        let enc = Encode::open(&output, &config, max, &frames, &reports_tx, steps)?;
        let dup = Duplicator::new(&output.output, &enc.gpu, Retry::Here)?;
        steps.step("duplication", "");
        steps.step("done", &format!("display={}", id.0));
        tracing::info!(display = id.0, name = %output.info.name, "capturing");
        // Read now, so the diagnostic log names the arm even in a run that loses nothing.
        recover::old();
        let now = Instant::now();
        Ok(Self {
            dup: Some(dup),
            reports,
            reports_tx,
            enc,
            display: id,
            sched: {
                let sched = Scheduler::new(config.fps);
                if config.quality == VideoQuality::Source {
                    sched.pace_by_bitrate(config.bitrate_kbps)
                } else {
                    sched
                }
            },
            bitrate: BitrateGate::new(config.bitrate_kbps),
            config,
            max,
            frames,
            backlog,
            tally,
            backpressure: Backpressure::default(),
            frame_index: 0,
            recovers_from: None,
            intra_next: false,
            faults: Faults::default(),
            rebuild_next: false,
            tries: 0,
            recovery: None,
            force_lost: Forced::from_env("WS_G50_FORCE_LOST_EVERY_MS", now),
            force_fault: Forced::from_env("WS_G50_FORCE_FAULT_EVERY_MS", now),
            last_dxgi: None,
        })
    }

    fn run(&mut self, commands: &std_mpsc::Receiver<Command>) -> Result<()> {
        loop {
            loop {
                match commands.try_recv() {
                    Ok(cmd) => self.handle(cmd),
                    Err(std_mpsc::TryRecvError::Empty) => break,
                    Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }
            while let Ok(report) = self.reports.try_recv() {
                match report {
                    Report::Lost { from, keyframe } => self.frame_lost(from, keyframe),
                    Report::Done { bytes } => self.sched.frame_done(Instant::now(), bytes),
                    Report::Closed => return Ok(()),
                }
            }
            match self.step(commands) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(e @ CaptureError::NoEncoder(_)) => return Err(e),
                Err(e) => self.recover(e)?,
            }
        }
    }

    /// One iteration: encode if due.
    fn step(&mut self, commands: &std_mpsc::Receiver<Command>) -> Result<bool> {
        let now = Instant::now();
        let mut holding = false;
        if self.sched.due(now) {
            let backlog = self.backlog.get();
            let was = self.backpressure.holding_since();
            holding = self.backpressure.hold(now, backlog);
            if holding && was.is_none() {
                diag!(
                    "hold",
                    "start backlog_ms={:.2}",
                    backlog.as_secs_f64() * 1000.0
                );
            }
            if !holding {
                if let Some(since) = was {
                    let how = if self.backpressure.holding_since().is_none() {
                        "caught_up"
                    } else {
                        "max_hold"
                    };
                    self.tally.frame_held();
                    diag!(
                        "hold",
                        "end {how} after_ms={:.2} backlog_ms={:.2}",
                        (now - since).as_secs_f64() * 1000.0,
                        backlog.as_secs_f64() * 1000.0
                    );
                }
                if let Some(job) = self.sched.poll(now) {
                    return self.encode(now, job);
                }
            }
        }
        let Some(dup) = self.dup.as_mut() else {
            return self.reacquire(commands);
        };
        let wait_ms = if holding {
            HOLD_POLL_MS
        } else {
            match self.sched.wake(now) {
                Wake::Frame(ms) => ms,
                Wake::Sleep(rest) => {
                    // The last sub-ms stretch before a held frame becomes ready, which
                    // `AcquireNextFrame` can't time: std sleeps on a high-resolution waitable
                    // timer where Windows has one (10 1803 on). Then look without waiting for an
                    // image that came in meanwhile, so the freshest one goes.
                    std::thread::sleep(rest);
                    0
                }
            }
        };
        if self.force_fault.due(now) {
            return Err(CaptureError::Platform(
                "forced by WS_G50_FORCE_FAULT_EVERY_MS".into(),
            ));
        }
        let forced = self.force_lost.due(now);
        let acquired = if forced {
            Acquired::Lost
        } else {
            dup.acquire(wait_ms)?
        };
        match acquired {
            Acquired::Frame {
                texture,
                accumulated,
                present_ms,
            } => {
                let captured = Instant::now();
                let enc = &mut self.enc;
                let target = enc.encoder.input();
                let in_slot = matches!(target, Ok(Some(_)));
                let result = target.and_then(|t| enc.converter.convert(&enc.gpu, &texture, t));
                dup.release();
                if ws_diag::enabled() {
                    let gap = self.last_dxgi.map(|t| captured - t);
                    diag!(
                        "dxgi",
                        "gap_ms={:.2} acc={accumulated} convert_ms={:.2} present_ms={:.2} direct={} in_slot={in_slot}",
                        gap.map_or(-1.0, |g| g.as_secs_f64() * 1000.0),
                        captured.elapsed().as_secs_f64() * 1000.0,
                        present_ms.unwrap_or(-1.0),
                        self.enc.converter.direct()
                    );
                }
                self.last_dxgi = Some(captured);
                result?;
                if let Some(r) = self.recovery.take() {
                    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
                    diag!(
                        "capture_recovered",
                        "why={} ms={:.2} reopen_ms={:.2} tries={}",
                        r.why,
                        ms(r.since.elapsed()),
                        r.reopened.map_or(-1.0, ms),
                        self.tries
                    );
                }
                self.tries = 0;
                self.tally.new_image();
                self.sched.new_image(captured);
            }
            Acquired::Nothing => {}
            Acquired::Lost => {
                diag!("dxgi_lost", "");
                tracing::debug!("desktop duplication lost, reopening");
                let why = if forced { "forced" } else { "lost" };
                self.recovery.get_or_insert_with(|| Recovery::new(why));
                self.dup = None;
            }
        }
        Ok(true)
    }

    /// Rebuilds the device, converter and encoder after a GPU or encoder error. Duplication is left
    /// closed for [`Self::reacquire`], which waits for a desktop that is locked right now. While
    /// the display is not listed, as after a driver reset, the rebuild is left to it as well.
    fn recover(&mut self, error: CaptureError) -> Result<()> {
        let started = Instant::now();
        if !self.faults.allow(started) {
            return Err(error);
        }
        self.recovery.get_or_insert_with(|| Recovery::new("fault"));
        diag!("capture_error", "rebuilding error={error}");
        tracing::warn!("capture error, rebuilding the encoder: {error}");
        if recover::old() {
            std::thread::sleep(recover::SETTLE);
            return self.switch_to(self.display, true, Retry::Here);
        }
        let (mut failed, mut no_encoder) = (0, 0);
        loop {
            let e = match self.rebuild() {
                Ok(()) => return Ok(()),
                Err(e) => e,
            };
            failed += 1;
            no_encoder += u32::from(matches!(e, CaptureError::NoEncoder(_)));
            match recover::after_failed_rebuild(&e, failed, no_encoder, started.elapsed()) {
                Rebuild::Again(wait) => {
                    tracing::debug!("rebuild failed, trying again in {wait:?}: {e}");
                    std::thread::sleep(wait);
                }
                Rebuild::AwaitDisplay => {
                    tracing::debug!("rebuilding once the display is back: {e}");
                    self.rebuild_later();
                    return Ok(());
                }
                Rebuild::GiveUp => return Err(e),
            }
        }
    }

    /// Leaves the rebuild to [`Self::reacquire`].
    fn rebuild_later(&mut self) {
        // A resize can be the first to notice the fault, with no recovery timed yet.
        self.recovery.get_or_insert_with(|| Recovery::new("fault"));
        self.dup = None;
        // Nothing may go into the old encoder meanwhile.
        self.sched.reset();
        self.rebuild_next = true;
    }

    /// Opens a new device, converter and encoder for the display being captured, and closes
    /// duplication, which belongs to the old device; [`Self::reacquire`] opens it again. On an
    /// error everything is as it was.
    fn rebuild(&mut self) -> Result<()> {
        let output = display::find(self.display)?;
        self.rebuild_on(&output)
    }

    /// [`Self::rebuild`] once the display has been looked up.
    fn rebuild_on(&mut self, output: &Output) -> Result<()> {
        let mut steps = OpenSteps::new("rebuild");
        let enc = Encode::open(
            output,
            &self.config,
            self.max,
            &self.frames,
            &self.reports_tx,
            &mut steps,
        )?;
        steps.step("done", &format!("display={}", output.info.id.0));
        // Before the new one opens: Windows gives a process one duplication per display.
        self.dup = None;
        self.enc = enc;
        self.rebuild_next = false;
        // The new converter holds no picture yet.
        self.sched.reset();
        Ok(())
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Keyframe => {
                diag!("cap_cmd", "keyframe");
                self.sched.request_keyframe()
            }
            Command::Recover(from) => self.recover_from(from),
            Command::Bitrate(kbps) => {
                self.bitrate.request(kbps);
                self.sched.bitrate_asked(Instant::now(), kbps);
                // A congestion cut must not wait out a backed-off idle repeat on a still
                // desktop (up to a second): it goes in with the next encode.
                if self.bitrate.urgent_cut_pending() {
                    self.sched.bitrate_cut();
                }
            }
            Command::Pause(paused) => self.sched.set_paused(Instant::now(), paused),
            Command::Hold(held) => self.sched.set_held(Instant::now(), held),
            Command::Resize(width, height, reply) => {
                let result = self.resize(width, height);
                if let Err(e) = &result {
                    tracing::warn!(width, height, "resize failed: {e}");
                }
                let _ = reply.send(result);
            }
            Command::Select(id, reply) => {
                let result = if id == self.display && self.dup.is_some() {
                    Ok(())
                } else {
                    self.switch_to(id, false, Retry::Here)
                };
                if let Err(e) = &result {
                    tracing::warn!(display = id.0, "display switch failed: {e}");
                }
                let _ = reply.send(result);
            }
        }
    }

    /// Frames from `from` on never reached the browser.
    fn recover_from(&mut self, from: u64) {
        let next = self.frame_index;
        if from >= next {
            return;
        }
        let invalidated = self.can_invalidate()
            && next - from <= MAX_INVALIDATE
            && self.settle_for_invalidate()
            && (from..next)
                .try_for_each(|i| self.enc.encoder.invalidate(i))
                .is_ok();
        diag!(
            "cap_cmd",
            "recover from={from} next={next} invalidated={invalidated}"
        );
        if invalidated {
            self.recovers_from = Some(self.recovers_from.map_or(from, |r| r.min(from)));
            self.intra_next |= next - from >= u64::from(DPB_FRAMES);
            self.sched.request_repair();
        } else {
            self.sched.request_keyframe();
        }
    }

    /// Whether the encoder can still skip lost frames. Not one that waits to be replaced: a broken
    /// one never gives its frames back, and [`Self::settle_for_invalidate`] would wait seconds for
    /// them, with every other command behind it. The new one starts with a keyframe anyway.
    fn can_invalidate(&self) -> bool {
        !self.rebuild_next && self.enc.encoder.can_invalidate()
    }

    /// Lets every frame still in the encoder finish.
    fn settle_for_invalidate(&mut self) -> bool {
        match self.enc.encoder.drain() {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!("encoder drain before invalidating: {e}");
                false
            }
        }
    }

    /// A frame never reached the consumer, and nor will the frames after it still in the encoder.
    fn frame_lost(&mut self, from: u64, keyframe: bool) {
        let next = self.frame_index;
        let invalidated = !keyframe
            && from < next
            && self.can_invalidate()
            && next - from <= MAX_INVALIDATE
            && self.settle_for_invalidate()
            && (from..next)
                .try_for_each(|i| self.enc.encoder.invalidate(i))
                .is_ok();
        diag!(
            "cap_cmd",
            "lost from={from} next={next} keyframe={keyframe} invalidated={invalidated}"
        );
        if invalidated {
            self.recovers_from = Some(self.recovers_from.map_or(from, |r| r.min(from)));
            self.intra_next |= next - from >= u64::from(DPB_FRAMES);
            self.sched.loss_reported();
        } else {
            self.sched.dropped();
        }
    }

    /// Changes the stream size. While the encoder waits to be rebuilt, or if that is what it comes
    /// to, the new one gets the size ([`recover::resize_can_wait`]).
    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if (width, height) == (self.config.width, self.config.height) {
            return Ok(());
        }
        if self.rebuild_next {
            self.resize_later(width, height);
            return Ok(());
        }
        let started = Instant::now();
        let converter = match Converter::new(&self.enc.gpu, width, height, self.config.fps) {
            Ok(converter) => converter,
            Err(e) if self.resize_can_wait(&e) => {
                tracing::warn!("resizing once the encoder is rebuilt: {e}");
                self.resize_later(width, height);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        self.config.width = width;
        self.config.height = height;
        let in_place = self.enc.encoder.resize(width, height);
        diag!(
            "capture_resize",
            "size={width}x{height} in_place={} ms={:.2}",
            in_place.is_ok(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        match in_place {
            Ok(()) => {
                self.enc.converter = converter;
                if let Err(e) = self.switch_to(self.display, false, Retry::Here) {
                    diag!("capture_resize", "dup_failed={e}");
                    tracing::warn!("reopening desktop duplication after resize: {e}");
                    self.dup = None;
                    self.recovery.get_or_insert_with(|| Recovery::new("lost"));
                    // The new textures are blank: a keyframe or repeat now would show that until
                    // the desktop is back.
                    self.sched.reset();
                }
                Ok(())
            }
            Err(e) => {
                tracing::debug!("resizing in place failed ({e}); opening a new encoder");
                self.max = (self.max.0.max(width), self.max.1.max(height));
                if recover::old() {
                    return self.switch_to(self.display, true, Retry::Here);
                }
                match self.rebuild() {
                    Err(e) if self.resize_can_wait(&e) => {
                        tracing::warn!("resizing once the display is back: {e}");
                        self.rebuild_later();
                        Ok(())
                    }
                    result => result,
                }
            }
        }
    }

    /// Whether a resize that failed with `error` is left to the next rebuild.
    fn resize_can_wait(&self, error: &CaptureError) -> bool {
        !recover::old() && recover::resize_can_wait(error, self.enc.gpu.lost())
    }

    /// Has the encoder opened next start at this size, and leaves the old one alone.
    fn resize_later(&mut self, width: u32, height: u32) {
        diag!(
            "capture_resize",
            "size={width}x{height} in_place=false later=true"
        );
        self.config.width = width;
        self.config.height = height;
        self.max = (self.max.0.max(width), self.max.1.max(height));
        self.rebuild_later();
    }

    /// Points capture at `id`.
    fn switch_to(&mut self, id: DisplayId, rebuild: bool, retry: Retry) -> Result<()> {
        let output = display::find(id)?;
        let new_gpu = !same_luid(output.adapter_luid, self.enc.luid);
        let rebuild = rebuild || self.rebuild_next;
        if (new_gpu || self.rebuild_next) && id == self.display && !recover::old() {
            // The display moved to another GPU, its driver was replaced, or the encoder broke while
            // the display was away: there is nothing to go back to, so the new encoder is kept even
            // if duplication doesn't open yet, and the next try doesn't have to open another.
            self.rebuild_on(&output)?;
            self.dup = Some(Duplicator::new(&output.output, &self.enc.gpu, retry)?);
        } else if rebuild || new_gpu {
            let mut steps = OpenSteps::new("rebuild");
            let enc = Encode::open(
                &output,
                &self.config,
                self.max,
                &self.frames,
                &self.reports_tx,
                &mut steps,
            )?;
            let dup = Duplicator::new(&output.output, &enc.gpu, retry)?;
            steps.step("duplication", "");
            steps.step("done", &format!("display={}", id.0));
            self.dup = None;
            self.enc = enc;
            self.rebuild_next = false;
            self.dup = Some(dup);
        } else {
            self.dup = None;
            self.dup = Some(Duplicator::new(&output.output, &self.enc.gpu, retry)?);
        }
        tracing::info!(display = id.0, name = %output.info.name, "capturing");
        diag!("capture_switch", "display={} rebuild={rebuild}", id.0);
        self.display = id;
        self.sched.reset();
        if let Some(r) = &mut self.recovery {
            r.reopened = Some(r.since.elapsed());
        }
        Ok(())
    }

    /// Whether only a rebuild helps: the device is gone (the driver was reset along with the
    /// desktop) or the encoder still has to be rebuilt after a fault, while the same GPU shows the
    /// display. A display that is not listed is waited for instead, since a reset can hide it for
    /// seconds, and one that came back on another GPU (a replaced driver counts as one) gets its
    /// new encoder from [`Self::switch_to`], however many tries that takes, unless no encoder is
    /// found twice ([`Reopen::failed`]).
    fn needs_rebuild(&self) -> bool {
        let same_gpu = |o: Output| same_luid(o.adapter_luid, self.enc.luid);
        (self.rebuild_next || self.enc.gpu.lost())
            && display::find(self.display).is_ok_and(same_gpu)
    }

    /// Reopens duplication after it was lost, retrying while the desktop is unavailable, however
    /// long that is: a locked PC is not a fault, and neither is one with no display. A display that
    /// has been missing for 3 s while another is listed is replaced by the primary one. The waits
    /// between tries are [`recover::retry_wait`]'s, and what a failed one leads to is
    /// [`Reopen::failed`]'s decision.
    fn reacquire(&mut self, commands: &std_mpsc::Receiver<Command>) -> Result<bool> {
        if recover::old() {
            return self.reacquire_old(commands);
        }
        let started = Instant::now();
        let mut reopen = Reopen::default();
        let mut at_least = Duration::ZERO;
        let (mut logged, mut logged_missing) = (false, false);
        loop {
            let wait = recover::retry_wait(self.tries).max(at_least);
            if !wait.is_zero() && !self.handle_for(commands, wait) {
                return Ok(false);
            }
            // One of the commands may have reopened it.
            if self.dup.is_some() {
                return Ok(true);
            }
            self.tries = self.tries.saturating_add(1);
            ws_desktop::follow_input_desktop();
            let Err(e) = self.switch_to(self.display, false, Retry::Caller) else {
                return Ok(true);
            };
            let broken = || self.needs_rebuild();
            at_least = Duration::ZERO;
            match reopen.failed(&e, Instant::now(), broken, primary_display) {
                Next::Retry(wait) => {
                    at_least = wait;
                    if !logged && started.elapsed() > Duration::from_secs(2) {
                        tracing::warn!("desktop unavailable, still retrying: {e}");
                        logged = true;
                    }
                }
                Next::AwaitDisplay => {
                    at_least = recover::NO_DISPLAY_WAIT;
                    if !logged_missing {
                        diag!("capture_no_display", "display={}", self.display.0);
                        tracing::warn!("no display to capture, waiting for one");
                        logged_missing = true;
                    }
                }
                Next::Switch(id) => {
                    tracing::warn!(from = self.display.0, to = id.0, "display gone, switching");
                    self.display = id;
                }
                Next::Fail => return Err(e),
            }
        }
    }

    /// [`Self::reacquire`] with `WS_G50_RECOVER=old`: a try every 100 ms, and the pipeline ends when
    /// no display is listed 3 s after the desktop was lost.
    fn reacquire_old(&mut self, commands: &std_mpsc::Receiver<Command>) -> Result<bool> {
        let started = Instant::now();
        let mut logged = false;
        loop {
            self.tries = self.tries.saturating_add(1);
            ws_desktop::follow_input_desktop();
            match self.switch_to(self.display, false, Retry::Caller) {
                Ok(()) => return Ok(true),
                Err(CaptureError::DisplayNotFound(_))
                    if started.elapsed() > Duration::from_secs(3) =>
                {
                    let primary = display::enumerate()?
                        .into_iter()
                        .find(|o| o.info.primary)
                        .ok_or(CaptureError::DisplayNotFound(self.display))?;
                    tracing::warn!(
                        from = self.display.0,
                        to = primary.info.id.0,
                        "display gone, switching"
                    );
                    self.display = primary.info.id;
                }
                Err(e @ CaptureError::NoEncoder(_)) => return Err(e),
                Err(e) => {
                    if !logged && started.elapsed() > Duration::from_secs(2) {
                        tracing::warn!("desktop unavailable, still retrying: {e}");
                        logged = true;
                    }
                }
            }
            match commands.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => self.handle(cmd),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
            }
            if self.dup.is_some() {
                return Ok(true);
            }
        }
    }

    /// Handles commands for `wait`, or until one of them reopens duplication. The whole wait, not
    /// just until the first command: those come several a second, and would each cost a try.
    /// `false` when the pipeline is being closed.
    fn handle_for(&mut self, commands: &std_mpsc::Receiver<Command>, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while self.dup.is_none() {
            match commands.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(cmd) => self.handle(cmd),
                Err(std_mpsc::RecvTimeoutError::Timeout) => break,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
        true
    }

    /// Queues the converter's current image for encoding; it is handed off once it comes out
    /// ([`deliver`]).
    fn encode(&mut self, now: Instant, job: EncodeJob) -> Result<bool> {
        let start = Instant::now();
        let intra = std::mem::take(&mut self.intra_next);
        let kbps = if job.idr || intra {
            self.bitrate.take_now()
        } else {
            self.bitrate.take_due(now)
        };
        let meta = FrameMeta {
            index: self.frame_index,
            display: self.display,
            codec: self.config.codec,
            width: self.config.width,
            height: self.config.height,
            captured: job.captured,
            recovers_from: self.recovers_from.take().filter(|_| !job.idr),
            idr: job.idr,
            intra,
            repair: self.sched.repair_requested(),
            why: self.sched.idr_cause(),
            repeat: job.captured == now,
            started: start,
            held: start.saturating_duration_since(job.captured),
            kbps: kbps.unwrap_or(self.config.bitrate_kbps),
        };
        if let Some(t) = &self.enc.gpu.timer {
            t.next_frame(self.frame_index);
        }
        self.enc.encoder.submit(
            self.enc.converter.output(),
            self.frame_index,
            job.idr,
            intra,
            kbps,
            meta,
        )?;
        // Once the frame is on its way, so looking never holds it up.
        if let Some(t) = &self.enc.gpu.timer {
            t.read_back();
        }
        if let Some(kbps) = kbps {
            let actual = self.enc.encoder.bitrate_kbps();
            if self.bitrate.settled(now, kbps, actual) {
                tracing::warn!(
                    asked_kbps = kbps,
                    running_kbps = actual,
                    "the encoder refused a bitrate"
                );
            }
            diag!("cap_cmd", "bitrate kbps={kbps} applied={actual}");
            self.config.bitrate_kbps = actual;
            self.sched.set_bitrate(actual);
            self.tally.set_encoder_kbps(actual);
        }
        self.frame_index += 1;
        // A frame lost on the way out comes back as a report.
        self.sched.encoded(now, job, true);
        Ok(true)
    }
}

/// The primary display, if Windows lists one right now.
fn primary_display() -> Option<DisplayId> {
    let displays = display::enumerate().ok()?;
    displays.iter().find(|o| o.info.primary).map(|o| o.info.id)
}

fn same_luid(a: LUID, b: LUID) -> bool {
    a.LowPart == b.LowPart && a.HighPart == b.HighPart
}
