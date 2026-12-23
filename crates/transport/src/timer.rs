//! Scheduling for the transport's own thread on Windows: fine timer resolution while a peer
//! connection exists, and the MMCSS "Games" class while the run loop runs.
//!
//! The run loop sleeps until str0m's next timeout (pacer slots, retransmits, stats), and at the
//! default 15.6 ms Windows tick those sleeps overshoot by up to a tick, which shows up as bursty
//! video and audio pacing. `timeBeginPeriod(1)` fixes that, but it also makes the whole machine
//! wake 1000 times a second and keeps the CPU out of its deeper idle states. The run loop lives as
//! long as the host does, while there is nothing to pace when no browser is connected: with no
//! session it sleeps for an hour at a time. So [`SessionTimer`] holds the 1 ms resolution only
//! while a session (a str0m peer connection, from the offer until it is closed or dies) exists.
//!
//! The game-audio and mic threads (`ws-audio`) ask for 1 ms resolution too, for as long as they
//! run: during a session and the 15 s park after it. The two don't need to coordinate: Windows
//! counts `timeBeginPeriod` calls per process and keeps the resolution until each has been matched
//! by a `timeEndPeriod` with the same value, so the resolution is 1 ms while either holds it and
//! goes back only when both have let go. Each side only ever ends what it began (a guard per
//! begin), which is what keeps that count right. Everything else that needs fine sleeps runs
//! inside a session: the 8 ms cursor poll and the capture pacer belong to the host's live session,
//! and the audio wake holds its own resolution.
//!
//! Measurement switch (GOAL-50 lever E12, G-D14): `WS_G50_TIMER=old`, read once per process, holds
//! the 1 ms resolution for the run loop's whole life, as before, so one binary can run both arms of
//! a paired comparison.

use std::sync::OnceLock;

use ws_diag::diag;

/// Asks Windows for 1 ms timer resolution until dropped.
pub(crate) struct FineTimer(());

impl FineTimer {
    pub(crate) fn new() -> Self {
        #[cfg(windows)]
        {
            unthrottle_process();
            // SAFETY: no pointer arguments; undone in Drop.
            unsafe {
                windows::Win32::Media::timeBeginPeriod(1);
            }
        }
        Self(())
    }
}

/// Opts the process out of EcoQoS and timer-resolution throttling.
#[cfg(windows)]
pub fn unthrottle_process() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: `state` outlives the call and its size is passed with it.
        let result = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                std::ptr::from_ref(&state).cast(),
                std::mem::size_of_val(&state) as u32,
            )
        };
        if let Err(e) = result {
            tracing::debug!("power throttling opt-out refused: {e}");
        }
    });
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: undoes exactly the call in `new`.
        unsafe {
            windows::Win32::Media::timeEndPeriod(1);
        }
    }
}

/// Whether the 1 ms resolution is held only during sessions: yes unless the measurement switch
/// `WS_G50_TIMER=old` is set (see the module docs). Read once.
fn session_scoped() -> bool {
    static SCOPED: OnceLock<bool> = OnceLock::new();
    *SCOPED.get_or_init(|| {
        let scoped = scoped_from_switch(std::env::var("WS_G50_TIMER").ok().as_deref());
        if !scoped {
            tracing::info!("WS_G50_TIMER=old: 1 ms timer resolution held while the transport runs");
        }
        scoped
    })
}

/// Session-scoped unless the switch says `old`.
fn scoped_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// The run loop's hold on [`FineTimer`]: while a session exists, or always under
/// `WS_G50_TIMER=old`.
pub(crate) struct SessionTimer {
    held: Option<FineTimer>,
    scoped: bool,
}

impl SessionTimer {
    pub(crate) fn new() -> Self {
        Self::with_scope(session_scoped())
    }

    fn with_scope(scoped: bool) -> Self {
        // The EcoQoS opt-out is for the process, not the timer, so it doesn't wait for a session.
        #[cfg(windows)]
        unthrottle_process();
        let held = (!scoped).then(FineTimer::new);
        diag!("fine_timer", "held={} scoped={scoped}", held.is_some());
        Self { held, scoped }
    }

    /// Takes or lets go of the 1 ms resolution as a session comes and goes.
    pub(crate) fn sync(&mut self, session: bool) {
        if !self.scoped || session == self.held.is_some() {
            return;
        }
        self.held = session.then(FineTimer::new);
        diag!("fine_timer", "held={session} scoped=true");
        tracing::debug!(held = session, "1 ms timer resolution");
    }

    #[cfg(test)]
    fn held(&self) -> bool {
        self.held.is_some()
    }
}

/// Puts the calling thread in the MMCSS "Games" class until dropped.
pub(crate) struct Mmcss {
    #[cfg(windows)]
    task: Option<windows::Win32::Foundation::HANDLE>,
}

impl Mmcss {
    pub(crate) fn enter() -> Self {
        #[cfg(windows)]
        {
            let mut index = 0;
            // SAFETY: `index` outlives the call; undone in Drop on this thread.
            let task = unsafe {
                windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(
                    windows::core::w!("Games"),
                    &mut index,
                )
            }
            .inspect_err(|e| tracing::debug!("MMCSS Games class refused: {e}"))
            .ok();
            Self { task }
        }
        #[cfg(not(windows))]
        Self {}
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(task) = self.task {
            // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this thread.
            let _ =
                unsafe { windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(task) };
        }
    }
}

#[cfg(test)]
mod session_timer_tests {
    use super::*;

    #[test]
    fn scoped_timer_is_held_only_while_a_session_exists() {
        let mut timer = SessionTimer::with_scope(true);
        assert!(!timer.held(), "no session yet");
        timer.sync(false);
        assert!(!timer.held());
        timer.sync(true);
        assert!(timer.held(), "a session takes it");
        timer.sync(true);
        assert!(timer.held());
        timer.sync(false);
        assert!(!timer.held(), "the session ended");
        timer.sync(true);
        assert!(timer.held(), "the next session takes it again");
    }

    #[test]
    fn old_timer_is_held_for_the_whole_run() {
        let mut timer = SessionTimer::with_scope(false);
        assert!(timer.held());
        for session in [false, true, false] {
            timer.sync(session);
            assert!(timer.held());
        }
    }

    #[test]
    fn the_switch_keeps_the_timer_all_the_time_only_for_old() {
        assert!(scoped_from_switch(None));
        assert!(scoped_from_switch(Some("")));
        assert!(scoped_from_switch(Some("new")));
        assert!(!scoped_from_switch(Some("old")));
        assert!(!scoped_from_switch(Some(" Old")));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessInformation, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    };

    #[test]
    fn the_process_opts_out_of_timer_and_speed_throttling() {
        super::unthrottle_process();
        let mut state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ..Default::default()
        };
        // SAFETY: `state` outlives the call and its size is passed with it.
        unsafe {
            GetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                std::ptr::from_mut(&mut state).cast(),
                std::mem::size_of_val(&state) as u32,
            )
        }
        .expect("GetProcessInformation(ProcessPowerThrottling)");
        let both = PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        assert_eq!(
            state.ControlMask & both,
            both,
            "control mask {:#x}",
            state.ControlMask
        );
        assert_eq!(
            state.StateMask & both,
            0,
            "state mask {:#x}",
            state.StateMask
        );
    }

    #[test]
    fn mmcss_games_class_is_granted() {
        let mmcss = super::Mmcss::enter();
        assert!(
            mmcss.task.is_some(),
            "AvSetMmThreadCharacteristicsW(\"Games\") refused"
        );
    }
}
