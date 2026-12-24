//! Waking the monitors for a connecting browser: Windows turns them off after an idle timeout, and
//! some take seconds to come back and be listed again. The decisions are here, the OS calls in
//! `platform.rs`.

use std::time::{Duration, Instant};

use ws_proto::{DisplayId, DisplayInfo};

pub use crate::platform::{display_state, wake_displays, watch_display_state};

/// How often to look again while waiting.
pub const TICK: Duration = Duration::from_millis(250);
/// How long video waits for the monitors.
const WINDOW: Duration = Duration::from_secs(10);
/// A nudge that hasn't turned the monitors on is sent again this much later.
const NUDGE_EVERY: Duration = Duration::from_secs(2);
const MAX_NUDGES: u32 = 4;
/// With no display chosen, how long the list must hold still before one is picked from it.
const SETTLE: Duration = Duration::from_secs(1);

/// The console display, as Windows reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayState {
    Off,
    On,
    Dimmed,
}

/// Unless the monitors are known to be on. `None` is unknown.
pub fn should_nudge(state: Option<DisplayState>) -> bool {
    state != Some(DisplayState::On)
}

/// Whether there is a display, and every chosen one is among them.
pub fn listed(displays: &[DisplayInfo], wanted: &[Option<DisplayId>]) -> bool {
    !displays.is_empty()
        && wanted
            .iter()
            .flatten()
            .all(|id| displays.iter().any(|d| d.id == *id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Look again after [`TICK`], nudging first if `nudge`.
    Wait { nudge: bool },
    /// Start video with whatever is there.
    Done(Option<Report>),
}

/// How waking sleeping monitors went, and how long it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    Woke(Duration),
    DidNotWake(Duration),
}

/// The last nudge sent, which outlives its connection.
#[derive(Debug, Clone, Copy)]
pub struct Nudge {
    at: Instant,
    /// The monitors were known to be off or dimmed.
    asleep: bool,
}

impl Nudge {
    pub fn new(at: Instant, state: Option<DisplayState>) -> Self {
        Self {
            at,
            asleep: is_off(state),
        }
    }

    /// The rest of the wait, for a new connection that finds the monitors on but perhaps not all
    /// back. `wanted`: see [`Wake::step`].
    pub fn resume(
        self,
        now: Instant,
        displays: &[DisplayInfo],
        wanted: &[Option<DisplayId>],
    ) -> Option<Wake> {
        let over = now.saturating_duration_since(self.at) >= WINDOW;
        let chosen = wanted.first().is_some_and(Option::is_some);
        if over || (chosen && listed(displays, wanted)) {
            return None;
        }
        let mut wake = Wake::new(self.at);
        wake.nudges = 1;
        wake.asleep = self.asleep;
        Some(wake)
    }
}

/// The chosen displays a wait is for. A second one that a wait ended without is left out until it
/// is listed again.
#[derive(Debug, Default)]
pub struct Absent(Option<DisplayId>);

impl Absent {
    pub fn seen(&mut self, displays: &[DisplayInfo]) {
        if displays.iter().any(|d| Some(d.id) == self.0) {
            self.0 = None;
        }
    }

    /// `main` first, as [`Wake::step`] takes them.
    pub fn wanted(
        &mut self,
        displays: &[DisplayInfo],
        main: Option<DisplayId>,
        second: Option<DisplayId>,
    ) -> [Option<DisplayId>; 2] {
        self.seen(displays);
        [main, second.filter(|id| Some(*id) != self.0)]
    }

    /// A wait has ended. An empty list says nothing about any one display.
    pub fn wait_ended(&mut self, displays: &[DisplayInfo], second: Option<DisplayId>) {
        if let Some(id) = second {
            if !displays.is_empty() && displays.iter().all(|d| d.id != id) {
                self.0 = Some(id);
            }
        }
    }
}

/// One wait for the monitors.
#[derive(Debug)]
pub struct Wake {
    started: Instant,
    /// Nudges sent; none if the monitors were on and only the display list was empty.
    nudges: u32,
    last_nudge: Instant,
    /// The monitors were known to be off or dimmed when nudged.
    asleep: bool,
    /// The display list and since when it has been like this with the monitors not known to be off.
    seen: Option<(Vec<DisplayInfo>, Instant)>,
}

impl Wake {
    /// A wait with no nudge; see [`Wake::nudged`].
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            nudges: 0,
            last_nudge: now,
            asleep: false,
            seen: None,
        }
    }

    /// A nudge was sent for a connection. The first one starts the window.
    pub fn nudged(&mut self, now: Instant, state: Option<DisplayState>) {
        if self.nudges == 0 {
            self.started = now;
            self.nudges = 1;
        }
        self.last_nudge = now;
        self.asleep |= is_off(state);
    }

    /// `wanted`: the chosen displays, the main one first, `None` where there is no choice.
    pub fn step(
        &mut self,
        now: Instant,
        state: Option<DisplayState>,
        displays: &[DisplayInfo],
        wanted: &[Option<DisplayId>],
    ) -> Step {
        let off = is_off(state);
        // A list from before the monitors are on says nothing about which of them will be back.
        let since = match &self.seen {
            _ if off => {
                self.seen = None;
                now
            }
            Some((seen, since)) if seen.as_slice() == displays => *since,
            _ => {
                self.seen = Some((displays.to_vec(), now));
                now
            }
        };
        let elapsed = now.saturating_duration_since(self.started);
        let listed = listed(displays, wanted);
        // After a nudge the first monitor back is not necessarily the one to stream.
        let settled = self.nudges == 0
            || wanted.first().is_some_and(Option::is_some)
            || now.saturating_duration_since(since) >= SETTLE;
        if (listed && settled && !off) || elapsed >= WINDOW {
            let report = match state {
                _ if self.nudges == 0 => None,
                Some(DisplayState::On) if listed => self.asleep.then_some(Report::Woke(elapsed)),
                // Nothing says whether they were ever asleep.
                None if listed => None,
                _ => Some(Report::DidNotWake(elapsed)),
            };
            return Step::Done(report);
        }
        let nudge = off
            && (1..MAX_NUDGES).contains(&self.nudges)
            && now.saturating_duration_since(self.last_nudge) >= NUDGE_EVERY;
        if nudge {
            self.nudges += 1;
            self.last_nudge = now;
        }
        Step::Wait { nudge }
    }
}

fn is_off(state: Option<DisplayState>) -> bool {
    matches!(state, Some(DisplayState::Off | DisplayState::Dimmed))
}

#[cfg(test)]
mod tests {
    use super::DisplayState::{Dimmed, Off, On};
    use super::*;

    fn display(id: u32) -> DisplayInfo {
        DisplayInfo {
            id: DisplayId(id),
            name: format!("D{id}"),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            primary: id == 1,
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn nudges_unless_the_monitors_are_on() {
        assert!(!should_nudge(Some(On)));
        assert!(should_nudge(Some(Off)));
        assert!(should_nudge(Some(Dimmed)));
        assert!(should_nudge(None));
    }

    #[test]
    fn waits_for_every_chosen_display() {
        let one = [display(1)];
        let both = [display(1), display(2)];
        assert!(!listed(&[], &[None, None]));
        assert!(listed(&one, &[None, None]));
        assert!(!listed(&one, &[Some(DisplayId(2)), None]));
        assert!(!listed(&one, &[Some(DisplayId(1)), Some(DisplayId(2))]));
        assert!(listed(&both, &[Some(DisplayId(2)), None]));
    }

    const WAIT: Step = Step::Wait { nudge: false };
    const FIRST: [Option<DisplayId>; 2] = [Some(DisplayId(1)), None];
    const NONE: [Option<DisplayId>; 2] = [None, None];

    fn woken(t: Instant, state: Option<DisplayState>) -> Wake {
        let mut wake = Wake::new(t);
        wake.nudged(t, state);
        wake
    }

    /// Steps every [`TICK`] to the end; returns when it nudged and how it ended.
    fn run_out(
        wake: &mut Wake,
        t: Instant,
        state: Option<DisplayState>,
        displays: &[DisplayInfo],
    ) -> (Vec<Duration>, Option<Report>) {
        let mut nudged = Vec::new();
        let mut now = t;
        loop {
            now += TICK;
            match wake.step(now, state, displays, &FIRST) {
                Step::Wait { nudge: true } => nudged.push(now - t),
                Step::Wait { nudge: false } => {}
                Step::Done(report) => return (nudged, report),
            }
        }
    }

    #[test]
    fn done_once_on_and_listed() {
        let t = Instant::now();
        let mut wake = woken(t, Some(Off));
        let one = [display(1)];
        assert_eq!(wake.step(t + TICK, Some(Off), &one, &FIRST), WAIT);
        assert_eq!(wake.step(t + secs(1), Some(On), &[], &FIRST), WAIT);
        assert_eq!(
            wake.step(t + secs(3), Some(On), &one, &FIRST),
            Step::Done(Some(Report::Woke(secs(3))))
        );
    }

    #[test]
    fn nudges_again_a_few_times_while_still_off_or_dimmed() {
        for state in [Off, Dimmed] {
            let t = Instant::now();
            let mut wake = woken(t, Some(state));
            let (nudged, report) = run_out(&mut wake, t, Some(state), &[display(1)]);
            assert_eq!(nudged, [secs(2), secs(4), secs(6)]);
            assert_eq!(report, Some(Report::DidNotWake(WINDOW)));
        }
    }

    #[test]
    fn a_missing_display_is_waited_for_then_given_up_on() {
        let t = Instant::now();
        let mut wake = woken(t, Some(Off));
        assert_eq!(
            wake.step(t + secs(9), Some(On), &[display(2)], &FIRST),
            WAIT
        );
        assert_eq!(
            wake.step(t + WINDOW, Some(On), &[display(2)], &FIRST),
            Step::Done(Some(Report::DidNotWake(WINDOW)))
        );
    }

    #[test]
    fn with_no_display_chosen_the_list_must_hold_still() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        let (one, both) = ([display(2)], [display(2), display(1)]);
        let mut wake = woken(t, Some(Off));
        assert_eq!(wake.step(ms(250), Some(On), &[], &NONE), WAIT);
        assert_eq!(wake.step(ms(1500), Some(On), &one, &NONE), WAIT);
        assert_eq!(wake.step(ms(2250), Some(On), &both, &NONE), WAIT);
        assert_eq!(wake.step(ms(3000), Some(On), &both, &NONE), WAIT);
        assert_eq!(
            wake.step(ms(3250), Some(On), &both, &NONE),
            Step::Done(Some(Report::Woke(Duration::from_millis(3250))))
        );
    }

    #[test]
    fn with_no_display_chosen_the_list_settles_only_once_the_monitors_are_on() {
        for state in [Off, Dimmed] {
            let t = Instant::now();
            let ms = |ms| t + Duration::from_millis(ms);
            let one = [display(2)];
            let mut wake = woken(t, Some(state));
            assert_eq!(wake.step(ms(250), Some(state), &one, &NONE), WAIT);
            assert_eq!(wake.step(ms(1500), Some(state), &one, &NONE), WAIT);
            assert_eq!(wake.step(ms(1750), Some(On), &one, &NONE), WAIT);
            assert_eq!(wake.step(ms(2500), Some(On), &one, &NONE), WAIT);
            assert_eq!(
                wake.step(ms(2750), Some(On), &one, &NONE),
                Step::Done(Some(Report::Woke(Duration::from_millis(2750))))
            );
            // A slow step in between doesn't count as time with the monitors on.
            let mut wake = woken(t, Some(state));
            assert_eq!(wake.step(ms(250), Some(state), &one, &NONE), WAIT);
            assert_eq!(wake.step(ms(3000), Some(On), &one, &NONE), WAIT);
        }
    }

    #[test]
    fn with_no_display_chosen_an_unknown_state_settles_too() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        let mut wake = woken(t, None);
        assert_eq!(wake.step(ms(250), None, &[display(1)], &NONE), WAIT);
        assert_eq!(
            wake.step(ms(1250), None, &[display(1)], &NONE),
            Step::Done(None)
        );
    }

    #[test]
    fn a_list_that_never_holds_still_ends_with_the_window() {
        let t = Instant::now();
        let mut wake = woken(t, Some(Off));
        for s in 1..10 {
            let list = [display(1 + s as u32 % 2)];
            assert_eq!(wake.step(t + secs(s), Some(On), &list, &NONE), WAIT);
        }
        assert_eq!(
            wake.step(t + WINDOW, Some(On), &[display(1)], &NONE),
            Step::Done(Some(Report::Woke(WINDOW)))
        );
    }

    #[test]
    fn an_empty_list_with_the_monitors_on_is_retried_without_nudges() {
        let t = Instant::now();
        let mut wake = Wake::new(t);
        for s in 1..10 {
            assert_eq!(wake.step(t + secs(s), Some(On), &[], &NONE), WAIT);
        }
        assert_eq!(
            wake.step(t + WINDOW, Some(On), &[], &NONE),
            Step::Done(None)
        );
        let mut wake = Wake::new(t);
        assert_eq!(
            wake.step(t + TICK, Some(On), &[display(1)], &NONE),
            Step::Done(None)
        );
    }

    #[test]
    fn a_nudge_during_a_wait_without_one_counts() {
        let t = Instant::now();
        let mut wake = Wake::new(t);
        assert_eq!(wake.step(t + secs(8), Some(On), &[], &FIRST), WAIT);
        wake.nudged(t + secs(8), Some(Off));
        let (nudged, report) = run_out(&mut wake, t + secs(8), Some(Off), &[]);
        assert_eq!(nudged, [secs(2), secs(4), secs(6)]);
        assert_eq!(report, Some(Report::DidNotWake(WINDOW)));
    }

    #[test]
    fn an_unknown_state_is_not_reported_as_asleep() {
        let t = Instant::now();
        let mut wake = woken(t, None);
        assert_eq!(
            wake.step(t + TICK, Some(On), &[display(1)], &FIRST),
            Step::Done(None)
        );
        let mut wake = woken(t, None);
        assert_eq!(
            wake.step(t + TICK, None, &[display(1)], &FIRST),
            Step::Done(None)
        );
        let mut wake = woken(t, None);
        assert_eq!(
            run_out(&mut wake, t, None, &[]),
            (vec![], Some(Report::DidNotWake(WINDOW)))
        );
    }

    #[test]
    fn a_new_connection_goes_on_waiting_for_the_chosen_display() {
        let t = Instant::now();
        let nudge = Nudge::new(t, Some(Off));
        let other = [display(2)];
        assert!(nudge.resume(t + secs(3), &[display(1)], &FIRST).is_none());
        assert!(nudge.resume(t + WINDOW, &other, &FIRST).is_none());
        // With no choice made, the list still has to settle.
        assert!(nudge.resume(t + secs(3), &other, &NONE).is_some());

        let mut wake = nudge.resume(t + secs(3), &other, &FIRST).unwrap();
        assert_eq!(wake.step(t + secs(9), Some(On), &other, &FIRST), WAIT);
        assert_eq!(
            wake.step(t + WINDOW, Some(On), &other, &FIRST),
            Step::Done(Some(Report::DidNotWake(WINDOW)))
        );
    }

    #[test]
    fn a_second_display_that_never_came_is_left_out_until_listed() {
        let (main, second) = (Some(DisplayId(1)), Some(DisplayId(2)));
        let one = [display(1)];
        let mut absent = Absent::default();
        absent.wait_ended(&[], second);
        assert_eq!(absent.wanted(&one, main, second), [main, second]);
        absent.wait_ended(&one, second);
        assert_eq!(absent.wanted(&one, main, second), [main, None]);
        absent.seen(&[display(1), display(2)]);
        assert_eq!(absent.wanted(&one, main, second), [main, second]);
    }
}
