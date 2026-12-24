//! Host audio latency (GOAL-50 A12): from the time a packet's first sample was captured to handing
//! that packet to RTP, as an `audio_latency` line at most once a second.
//!
//! The time of capture is what the source gives the encoder: on Windows, when the buffer was read
//! less all that was waiting in it. It is not the time WASAPI gives with a loopback buffer, which is
//! when the sample will be heard, some 20 to 40 ms ahead. So a capture thread that wakes up late is
//! not seen until the next buffer has arrived.
//!
//! The two ends are in different crates and a packet doesn't carry that time:
//! [`ws_proto::AudioPacket::capture_time`] runs on the sample clock, which may be some 20 ms ahead
//! of it, or behind. Rather than add a field to the packet and to the pipe between the host's
//! processes for a diagnostic, the encoder leaves the time here under the packet's `capture_time`,
//! and whoever hands the packet on picks it up. Both must be in the same process. With `WS_DIAG` off
//! both calls return at once.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use ws_proto::{MicrosMono, mono_now};

/// Packets remembered between the two ends. Those dropped on the way, or captured while no browser
/// is connected, are never picked up; they leave when newer ones need the room.
const WAITING: usize = 256;
/// The least time between lines.
const EVERY_MICROS: u64 = 1_000_000;

static LATENCY: Mutex<Latency> = Mutex::new(Latency::new());

/// Notes that the first sample of the packet stamped `capture_time` was captured at `at`.
/// Call it before the packet is sent on.
pub fn captured(capture_time: MicrosMono, at: MicrosMono) {
    if crate::enabled() {
        lock().captured(capture_time, at);
    }
}

/// Notes that the packet stamped `capture_time` was handed on just now, `to` naming where. Does
/// nothing for a packet [`captured`] was not called for.
pub fn handed(capture_time: MicrosMono, to: &str) {
    if !crate::enabled() {
        return;
    }
    let summary = lock().handed(capture_time, mono_now());
    if let Some(s) = summary {
        crate::write(
            "audio_latency",
            format_args!(
                "to={to} n={} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
                s.packets,
                s.p50 as f64 / 1000.0,
                s.p95 as f64 / 1000.0,
                s.max as f64 / 1000.0
            ),
        );
    }
}

fn lock() -> std::sync::MutexGuard<'static, Latency> {
    LATENCY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Latencies in microseconds. Signed, so that a time of capture in the future shows as such.
#[derive(Debug, PartialEq, Eq)]
struct Summary {
    packets: usize,
    p50: i64,
    p95: i64,
    max: i64,
}

struct Latency {
    /// `capture_time` and real time of capture of packets not handed on yet, oldest first.
    waiting: VecDeque<(MicrosMono, MicrosMono)>,
    /// Latencies since the last summary.
    taken: Vec<i64>,
    /// When the last summary was, or the first packet.
    since: Option<MicrosMono>,
}

impl Latency {
    const fn new() -> Self {
        Self {
            waiting: VecDeque::new(),
            taken: Vec::new(),
            since: None,
        }
    }

    fn captured(&mut self, capture_time: MicrosMono, at: MicrosMono) {
        if self.waiting.len() == WAITING {
            self.waiting.pop_front();
        }
        self.waiting.push_back((capture_time, at));
    }

    /// The summary of the packets since the last one, if it is time for the next.
    fn handed(&mut self, capture_time: MicrosMono, now: MicrosMono) -> Option<Summary> {
        let index = self.waiting.iter().position(|w| w.0 == capture_time)?;
        let at = self.waiting[index].1;
        // Packets go out in order, so those before it were dropped.
        self.waiting.drain(..=index);
        self.taken.push(now as i64 - at as i64);
        let since = *self.since.get_or_insert(now);
        if now.saturating_sub(since) < EVERY_MICROS {
            return None;
        }
        self.since = Some(now);
        self.taken.sort_unstable();
        let n = self.taken.len();
        // Nearest rank: the smallest value that `p` percent of them don't exceed.
        let percentile = |p: usize| self.taken[(n * p).div_ceil(100) - 1];
        let summary = Summary {
            packets: n,
            p50: percentile(50),
            p95: percentile(95),
            max: self.taken[n - 1],
        };
        self.taken.clear();
        Some(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_up_once_a_second() {
        let mut l = Latency::new();
        // Packet `i` is handed on 10 ms after the one before, with 1 to 100 ms of latency.
        let mut lines = vec![];
        for i in 0..=200u64 {
            let now = 1_000_000 + i * 10_000;
            l.captured(i, now - (i % 100 + 1) * 1000);
            if let Some(s) = l.handed(i, now) {
                lines.push((i, s));
            }
        }
        assert_eq!(lines.len(), 2);
        // The first window has one packet more: it starts with a packet, not after one.
        assert_eq!((lines[0].0, lines[0].1.packets), (100, 101));
        let second = Summary {
            packets: 100,
            p50: 50_000,
            p95: 95_000,
            max: 100_000,
        };
        assert_eq!(lines[1], (200, second));
    }

    #[test]
    fn a_time_of_capture_in_the_future_is_negative() {
        let mut l = Latency::new();
        l.captured(1, 1_000);
        assert_eq!(l.handed(1, 900), None);
        assert_eq!(l.taken, [-100]);
    }

    #[test]
    fn dropped_and_unknown_packets_are_passed_over() {
        let mut l = Latency::new();
        for i in 0..1_000 {
            l.captured(i, i);
        }
        assert_eq!(l.waiting.len(), WAITING);
        // Gone for want of room, and never captured.
        assert_eq!(l.handed(0, 5_000), None);
        assert_eq!(l.handed(5_000, 5_000), None);
        assert!(l.taken.is_empty());
        // The ones before it go with it.
        assert_eq!(l.handed(990, 1_990), None);
        assert_eq!(l.taken, [1_000]);
        assert_eq!(l.waiting.len(), 9);
    }
}
