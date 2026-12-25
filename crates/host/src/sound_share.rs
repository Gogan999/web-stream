//! Room for game sound in the video's bitrate (GOAL-50 G-D38).
//!
//! The encoder gets 0.75 of the bandwidth estimate, and the quarter left over used to be all there
//! was for game sound. That is enough on a fast link, but at an estimate of 1.3 Mb/s it is 325 kb/s
//! and the sound can take 510, or twice as much while it goes out twice: more was sent than the link
//! carries, the queue stood, and the sound suffered with the picture. So the video also stays under
//! [`LINK_SHARE`] of the estimate less the sound ([`video_bps`]), which matters below an estimate of
//! 2.6 Mb/s at 510 kb/s of sound sent once, and nowhere above 5.1.
//!
//! What counts is what the sound really takes, which the host knows from the packets it hands over:
//! the bitrate the user set is only what Opus aims for, and a silent PC sends next to nothing. The
//! highest rate of the last [`KEEP`] counts, so the picture does not swing with every pause in the
//! sound. When a silent PC starts to play, the video makes room with the next stats report, up to a
//! second later.
//!
//! **Measurement switch:** `WS_G50_AUDIO_SHARE=old` (read once) leaves the sound out, as before.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ws_audio::encode::MAX_REDUNDANT_FRAME_BYTES;

/// Video stays this far below the bandwidth estimate.
const VIDEO_SHARE: f64 = 0.75;
/// Video and sound together stay this far below it.
const LINK_SHARE: f64 = 0.95;
/// How long a rate of the sound counts.
const KEEP: Duration = Duration::from_secs(10);
/// Bytes counted over less than this say little about the rate.
const SHORTEST: Duration = Duration::from_millis(500);

/// Whether the video leaves room for the sound: yes unless the measurement switch
/// `WS_G50_AUDIO_SHARE=old` is set (see the module docs). Read once per process.
pub(crate) fn leaves_room() -> bool {
    static ROOM: OnceLock<bool> = OnceLock::new();
    *ROOM.get_or_init(|| {
        let room = room_from_switch(std::env::var("WS_G50_AUDIO_SHARE").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_AUDIO_SHARE old={}", !room);
        room
    })
}

/// What [`leaves_room`] says for a value of the switch; anything but `old` is the default.
fn room_from_switch(value: Option<&str>) -> bool {
    value.is_none_or(|v| !v.trim().eq_ignore_ascii_case("old"))
}

/// The bits per second of a bandwidth estimate that are for video; `sound_kbps` is what game sound
/// takes, `None` if it is not to be counted.
pub(crate) fn video_bps(estimate_bps: u64, sound_kbps: Option<u32>) -> f64 {
    let estimate = estimate_bps as f64;
    let video = estimate * VIDEO_SHARE;
    match sound_kbps {
        Some(kbps) => video
            .min(estimate * LINK_SHARE - f64::from(kbps) * 1000.0)
            .max(0.0),
        None => video,
    }
}

/// The estimate from which the video gets `kbps`, if the sound leaves it room.
pub(crate) fn estimate_for(kbps: f64) -> u64 {
    (kbps * 1000.0 / VIDEO_SHARE) as u64
}

/// What game sound really sends, one copy of it.
#[derive(Debug)]
pub(crate) struct SoundRate {
    bytes: Arc<AtomicU64>,
    /// Since when `bytes` counts.
    since: Instant,
    /// The rates of the last [`KEEP`] in kb/s, and when each came.
    recent: VecDeque<(Instant, u32)>,
}

impl SoundRate {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            bytes: Arc::default(),
            since: now,
            recent: VecDeque::new(),
        }
    }

    /// Where whoever sends the packets adds up their bytes.
    pub(crate) fn counter(&self) -> Arc<AtomicU64> {
        self.bytes.clone()
    }

    /// Forgets what was sent: for a new connection or another bitrate.
    pub(crate) fn restart(&mut self, now: Instant) {
        self.bytes.store(0, Ordering::Relaxed);
        self.since = now;
        self.recent.clear();
    }

    /// Takes in what was sent since the last call.
    pub(crate) fn measure(&mut self, now: Instant) {
        let time = now.saturating_duration_since(self.since);
        if time < SHORTEST {
            return;
        }
        self.since = now;
        let bytes = self.bytes.swap(0, Ordering::Relaxed);
        let kbps = (bytes as f64 * 8.0 / 1000.0 / time.as_secs_f64()).round() as u32;
        self.recent
            .retain(|(at, _)| now.saturating_duration_since(*at) < KEEP);
        self.recent.push_back((now, kbps));
    }

    /// The last rate measured.
    pub(crate) fn last(&self) -> Option<u32> {
        self.recent.back().map(|(_, kbps)| *kbps)
    }

    /// What to leave room for, in kb/s: the highest rate of late, or `set_kbps`, what Opus aims for,
    /// while none was measured; two of them if sound goes out `twice`, when the encoder keeps each
    /// frame of `frame_ms` small enough for two to fit a packet.
    pub(crate) fn kbps(&self, set_kbps: u32, frame_ms: u32, twice: bool) -> u32 {
        let once = self.recent.iter().map(|(_, k)| *k).max();
        let once = once.unwrap_or(set_kbps);
        if twice {
            2 * once.min(MAX_REDUNDANT_FRAME_BYTES as u32 * 8 / frame_ms.max(1))
        } else {
            once
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_is_left_unless_the_switch_says_old() {
        for value in [None, Some(""), Some("new"), Some("0")] {
            assert!(room_from_switch(value), "{value:?}");
        }
        for value in ["old", " OLD "] {
            assert!(!room_from_switch(Some(value)), "{value:?}");
        }
    }

    #[test]
    fn video_and_sound_together_fit_the_estimate() {
        // The case that filled the queue: 975 of video and 510 of sound at 1300.
        assert_eq!(video_bps(1_300_000, None), 975_000.0);
        assert_eq!(video_bps(1_300_000, Some(510)), 725_000.0);
        assert_eq!(video_bps(1_300_000, Some(1020)), 215_000.0);
        assert_eq!(video_bps(1_000_000, Some(1020)), 0.0);
        // Silence, and a fast link, leave the video its 0.75.
        assert_eq!(video_bps(1_300_000, Some(0)), 975_000.0);
        assert_eq!(video_bps(2_600_000, Some(510)), 1_950_000.0);
        assert_eq!(video_bps(5_100_000, Some(1020)), 3_825_000.0);
        assert_eq!(video_bps(estimate_for(20_000.0), None), 19_999_999.5);
    }

    /// `rate` after a second in which `kbps` went out.
    fn second(rate: &mut SoundRate, now: &mut Instant, kbps: u64) {
        rate.counter().fetch_add(kbps * 1000 / 8, Ordering::Relaxed);
        *now += Duration::from_secs(1);
        rate.measure(*now);
    }

    #[test]
    fn the_set_rate_counts_until_one_is_measured() {
        let mut now = Instant::now();
        let mut rate = SoundRate::new(now);
        assert_eq!((rate.kbps(510, 10, false), rate.last()), (510, None));
        // The report right after the start says nothing yet, and loses nothing.
        rate.counter().fetch_add(1000, Ordering::Relaxed);
        rate.measure(now + SHORTEST / 2);
        assert_eq!(rate.last(), None);
        second(&mut rate, &mut now, 400);
        assert_eq!((rate.kbps(510, 10, false), rate.last()), (408, Some(408)));
        rate.restart(now);
        assert_eq!((rate.kbps(192, 10, false), rate.last()), (192, None));
    }

    #[test]
    fn a_pause_in_the_sound_keeps_its_room_and_silence_gives_it_up() {
        let mut now = Instant::now();
        let mut rate = SoundRate::new(now);
        second(&mut rate, &mut now, 480);
        for _ in 0..9 {
            second(&mut rate, &mut now, 1);
            assert_eq!(rate.kbps(510, 10, false), 480);
        }
        second(&mut rate, &mut now, 1);
        assert_eq!(rate.kbps(510, 10, false), 1);
        // Sound again counts with the first report.
        second(&mut rate, &mut now, 480);
        assert_eq!(rate.kbps(510, 10, false), 480);
        for _ in 0..1000 {
            second(&mut rate, &mut now, 480);
        }
        assert!(rate.recent.len() <= 10, "{}", rate.recent.len());
    }

    #[test]
    fn sound_sent_twice_counts_twice_at_what_fits_a_packet() {
        let rate = SoundRate::new(Instant::now());
        assert_eq!(rate.kbps(128, 20, true), 256);
        // Two frames of 20 ms at 510 kb/s do not fit, so the encoder makes them smaller.
        let twice = rate.kbps(510, 20, true);
        assert!((400..510).contains(&twice), "{twice}");
        let twice = rate.kbps(510, 10, true);
        assert!((850..1020).contains(&twice), "{twice}");
    }
}
