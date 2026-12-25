//! The ordinary log's summary of a stream (GOAL-50 G-D39): at most one line a minute while a
//! browser is connected, and one for the whole connection when it ends.
//!
//! What a phone does on a mobile network can only be seen on that phone and that network, by a user
//! who has no diagnostic log running. So the once-a-second stats the host holds anyway are added up
//! here and written out short enough to be always on. A minute in which nothing moved and nothing
//! went wrong gets no line, or a browser left open overnight would fill the log.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::time::{Duration, Instant};

/// The least time between two lines.
const LINE_GAP: Duration = Duration::from_secs(60);
/// A second with at least this many new desktop images is one in which the picture moved: a
/// blinking caret or a clock makes a few, the slowest film 24.
const MOVING_IMAGES: u32 = 10;
/// An encoder target under this is hardly a stream, in kb/s.
const LOW_KBPS: u32 = 1000;
/// Different picture sizes or routes told apart in one summary; a browser can ask for any size.
const SHARES_MAX: usize = 8;

/// How the packets travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Udp,
    Tcp,
}

impl Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        })
    }
}

/// A picture size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Size(pub u32, pub u32);

impl Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}x{}", self.0, self.1)
    }
}

/// Game sound in one second.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sound {
    /// The bitrate it is set to.
    pub set_kbps: u32,
    /// What it really sent, one copy of it; next to nothing when the PC is silent.
    pub sent_kbps: Option<u32>,
    /// It goes out twice.
    pub twice: bool,
}

/// What one of the transport's once-a-second reports, and the host's own counters, say about the
/// main monitor's stream, and in part about the connection.
#[derive(Debug, Clone)]
pub(crate) struct Second {
    /// New desktop images.
    pub images: u32,
    /// Frames handed to the transport.
    pub sent: u32,
    /// Frames that waited for the transport's queue before they were encoded.
    pub held: u32,
    /// Frames the transport dropped, of both monitors: it does not count them apart.
    pub dropped: u32,
    /// Frames the browser says it decoded.
    pub decoded: Option<f32>,
    /// The bitrate the encoder is asked for.
    pub target_kbps: u32,
    /// The most that can be, by the browser's setting and the codec.
    pub limit_kbps: u32,
    /// str0m's raw estimate.
    pub estimate_kbps: Option<u32>,
    pub rtt: Option<Duration>,
    /// 0..=1.
    pub loss: Option<f32>,
    pub size: Size,
    pub route: Option<Route>,
    /// `None` when game sound is off.
    pub sound: Option<Sound>,
}

impl Second {
    /// Something went wrong that is worth a line even if the picture stood still. Loss alone is not:
    /// what it does to the sound has lines of its own.
    fn trouble(&self) -> bool {
        self.dropped > 0 || (self.target_kbps < LOW_KBPS && self.target_kbps < self.limit_kbps)
    }
}

/// The least, middle and largest of some figures, without keeping them all.
#[derive(Debug, Clone, Default)]
struct Spread {
    range: Option<(u32, u32)>,
    /// How often each came, to three digits, which bounds how many there can be.
    counts: BTreeMap<u32, u32>,
}

impl Spread {
    fn add(&mut self, v: u32) {
        let (least, most) = self.range.unwrap_or((v, v));
        self.range = Some((least.min(v), most.max(v)));
        let mut unit = 1;
        while v / unit >= 1000 {
            unit *= 10;
        }
        *self.counts.entry(v / unit * unit).or_default() += 1;
    }

    fn median(&self) -> u32 {
        let half = self.counts.values().sum::<u32>().div_ceil(2);
        let mut seen = 0;
        for (&v, &n) in &self.counts {
            seen += n;
            if seen >= half {
                return v;
            }
        }
        0
    }

    /// `name=least/median/most`, or nothing if no figure came.
    fn write(&self, f: &mut fmt::Formatter, name: &str) -> fmt::Result {
        let Some((least, most)) = self.range else {
            return Ok(());
        };
        // The median is rounded down, and must not come out below the least.
        write!(f, " {name}={least}/{}/{most}", self.median().max(least))
    }
}

/// The seconds each of a few things lasted, in the order they first came.
#[derive(Debug, Clone)]
struct Shares<T> {
    seconds: Vec<(T, u32)>,
    /// Those there was no room for.
    other: u32,
}

impl<T> Default for Shares<T> {
    fn default() -> Self {
        Self {
            seconds: Vec::new(),
            other: 0,
        }
    }
}

impl<T: Copy + PartialEq + Display> Shares<T> {
    fn add(&mut self, what: T) {
        if let Some((_, n)) = self.seconds.iter_mut().find(|(w, _)| *w == what) {
            *n += 1;
        } else if self.seconds.len() < SHARES_MAX {
            self.seconds.push((what, 1));
        } else {
            self.other += 1;
        }
    }

    /// `name=what`, with the seconds of each if there were several, or nothing if there was none.
    fn write(&self, f: &mut fmt::Formatter, name: &str) -> fmt::Result {
        match self.seconds[..] {
            [] => return Ok(()),
            [(only, _)] => return write!(f, " {name}={only}"),
            _ => {}
        }
        for (i, (what, n)) in self.seconds.iter().enumerate() {
            let before = if i == 0 {
                format!(" {name}=")
            } else {
                ",".into()
            };
            write!(f, "{before}{what}:{n}s")?;
        }
        if self.other > 0 {
            write!(f, ",other:{}s", self.other)?;
        }
        Ok(())
    }
}

/// Some seconds of a stream, added up. Displayed as the line's `name=value` figures; one that never
/// came is left out, which is not the same as a 0.
#[derive(Debug, Clone, Default)]
pub(crate) struct Totals {
    seconds: u32,
    /// Seconds with [`Second::trouble`].
    troubled: u32,
    /// Seconds in which the picture moved, and the frames sent in them.
    moved: u32,
    moved_sent: u32,
    /// Of those, the seconds the browser reported for, and the frames it decoded in them.
    moved_reported: u32,
    moved_decoded: f64,
    held: u32,
    dropped: u32,
    target_kbps: Spread,
    low: u32,
    estimate_kbps: Spread,
    rtt_ms: Spread,
    loss: f64,
    loss_reports: u32,
    loss_max: f32,
    sizes: Shares<Size>,
    routes: Shares<Route>,
    /// The latest rate set; `None` when off.
    sound_set: Option<u32>,
    sound_sent: Spread,
    sound_twice: u32,
}

impl Totals {
    fn add(&mut self, s: &Second) {
        self.seconds += 1;
        self.troubled += u32::from(s.trouble());
        if s.images >= MOVING_IMAGES {
            self.moved += 1;
            self.moved_sent = self.moved_sent.saturating_add(s.sent);
            if let Some(decoded) = s.decoded {
                self.moved_reported += 1;
                self.moved_decoded += f64::from(decoded);
            }
        }
        self.held = self.held.saturating_add(s.held);
        self.dropped = self.dropped.saturating_add(s.dropped);
        self.target_kbps.add(s.target_kbps);
        self.low += u32::from(s.target_kbps < LOW_KBPS);
        if let Some(kbps) = s.estimate_kbps {
            self.estimate_kbps.add(kbps);
        }
        if let Some(rtt) = s.rtt {
            self.rtt_ms
                .add(u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX));
        }
        if let Some(loss) = s.loss {
            self.loss += f64::from(loss);
            self.loss_reports += 1;
            self.loss_max = self.loss_max.max(loss);
        }
        self.sizes.add(s.size);
        if let Some(route) = s.route {
            self.routes.add(route);
        }
        self.sound_set = s.sound.map(|s| s.set_kbps);
        if let Some(sound) = s.sound {
            self.sound_twice += u32::from(sound.twice);
            if let Some(kbps) = sound.sent_kbps {
                self.sound_sent.add(kbps);
            }
        }
    }

    /// Nothing moved and nothing went wrong.
    fn quiet(&self) -> bool {
        self.moved == 0 && self.troubled == 0
    }
}

impl Display for Totals {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "seconds={} moved_s={}", self.seconds, self.moved)?;
        if self.moved_reported > 0 {
            let fps = self.moved_decoded / f64::from(self.moved_reported);
            write!(f, " delivered_fps={fps:.1}")?;
        }
        if self.moved > 0 {
            let fps = f64::from(self.moved_sent) / f64::from(self.moved);
            write!(f, " sent_fps={fps:.1}")?;
        }
        self.target_kbps.write(f, "target_kbps")?;
        write!(f, " under_1m_s={}", self.low)?;
        self.estimate_kbps.write(f, "estimate_kbps")?;
        self.rtt_ms.write(f, "rtt_ms")?;
        if self.loss_reports > 0 {
            let mean = self.loss / f64::from(self.loss_reports);
            write!(
                f,
                " loss_pct={:.1} loss_max_pct={:.1}",
                mean * 100.0,
                self.loss_max * 100.0
            )?;
        }
        write!(f, " held={} dropped={}", self.held, self.dropped)?;
        self.sizes.write(f, "size")?;
        self.routes.write(f, "route")?;
        let Some(kbps) = self.sound_set else {
            return write!(f, " sound=off");
        };
        write!(f, " sound_set_kbps={kbps}")?;
        self.sound_sent.write(f, "sound_kbps")?;
        write!(f, " sound_twice_s={}", self.sound_twice)
    }
}

/// One connection's summary.
#[derive(Debug)]
pub(crate) struct StreamLog {
    total: Totals,
    /// Since the last line, or since a quiet minute ended.
    minute: Totals,
    minute_since: Instant,
}

impl StreamLog {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            total: Totals::default(),
            minute: Totals::default(),
            minute_since: now,
        }
    }

    /// Takes a second in; returns the minute to log now, if any.
    pub(crate) fn second(&mut self, now: Instant, s: &Second) -> Option<Totals> {
        self.total.add(s);
        self.minute.add(s);
        if now.saturating_duration_since(self.minute_since) < LINE_GAP {
            return None;
        }
        self.minute_since = now;
        let minute = std::mem::take(&mut self.minute);
        (!minute.quiet()).then_some(minute)
    }

    /// The whole connection; `None` if it had no video for a stats report to be about.
    pub(crate) fn total(&self) -> Option<&Totals> {
        (self.total.seconds > 0).then_some(&self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second of 60 fps motion with all well.
    fn moving() -> Second {
        Second {
            images: 60,
            sent: 60,
            held: 0,
            dropped: 0,
            decoded: Some(59.0),
            target_kbps: 15_000,
            limit_kbps: 20_000,
            estimate_kbps: Some(21_234),
            rtt: Some(Duration::from_millis(40)),
            loss: Some(0.0),
            size: Size(1920, 1080),
            route: Some(Route::Udp),
            sound: Some(Sound {
                set_kbps: 510,
                sent_kbps: Some(480),
                twice: false,
            }),
        }
    }

    /// A still desktop: idle repeats only.
    fn still() -> Second {
        Second {
            images: 1,
            sent: 2,
            decoded: Some(2.0),
            ..moving()
        }
    }

    #[test]
    fn a_line_has_the_figures_that_explain_a_collapse() {
        let t = Instant::now();
        let mut log = StreamLog::new(t);
        let mut lines = Vec::new();
        for i in 1..=60 {
            let s = match i {
                1..=40 => moving(),
                41..=50 => Second {
                    images: 58,
                    sent: 20,
                    held: 15,
                    dropped: 2,
                    decoded: Some(17.0),
                    target_kbps: 500,
                    estimate_kbps: Some(667),
                    rtt: Some(Duration::from_millis(180)),
                    loss: Some(0.12),
                    size: Size(720, 400),
                    route: Some(Route::Tcp),
                    sound: Some(Sound {
                        set_kbps: 510,
                        sent_kbps: Some(440),
                        twice: true,
                    }),
                    ..moving()
                },
                _ => still(),
            };
            lines.extend(log.second(t + Duration::from_secs(i), &s));
        }
        assert_eq!(
            lines.iter().map(Totals::to_string).collect::<Vec<_>>(),
            ["seconds=60 moved_s=50 delivered_fps=50.6 sent_fps=52.0 \
                 target_kbps=500/15000/15000 under_1m_s=10 estimate_kbps=667/21200/21234 \
                 rtt_ms=40/40/180 loss_pct=2.0 loss_max_pct=12.0 held=150 dropped=20 \
                 size=1920x1080:50s,720x400:10s route=udp:50s,tcp:10s \
                 sound_set_kbps=510 sound_kbps=440/480/480 sound_twice_s=10"]
        );
    }

    #[test]
    fn at_most_one_line_a_minute_and_none_for_a_quiet_one() {
        let t = Instant::now();
        let mut log = StreamLog::new(t);
        let mut lines = Vec::new();
        for i in 1..=600 {
            // Moving in the first three minutes and once in the ninth.
            let s = if i <= 180 || i == 500 {
                moving()
            } else {
                still()
            };
            if let Some(line) = log.second(t + Duration::from_secs(i), &s) {
                lines.push((i, line.seconds, line.moved));
            }
        }
        assert_eq!(
            lines,
            [(60, 60, 60), (120, 60, 60), (180, 60, 60), (540, 60, 1)]
        );
        let total = log.total().unwrap();
        assert_eq!((total.seconds, total.moved), (600, 181));
    }

    #[test]
    fn a_still_picture_on_a_collapsed_link_is_not_quiet() {
        let mut t = Totals::default();
        t.add(&still());
        assert!(t.quiet());
        t.add(&Second {
            target_kbps: 999,
            ..still()
        });
        assert!(!t.quiet());
        // Unless the user wants it that low.
        let mut t = Totals::default();
        t.add(&Second {
            target_kbps: 800,
            limit_kbps: 800,
            ..still()
        });
        assert!(t.quiet());
    }

    #[test]
    fn what_never_came_is_left_out() {
        let t = Instant::now();
        let mut log = StreamLog::new(t);
        assert!(log.total().is_none());
        log.second(
            t,
            &Second {
                decoded: None,
                estimate_kbps: None,
                rtt: None,
                loss: None,
                route: None,
                sound: None,
                ..still()
            },
        );
        assert_eq!(
            log.total().unwrap().to_string(),
            "seconds=1 moved_s=0 target_kbps=15000/15000/15000 under_1m_s=0 held=0 dropped=0 \
             size=1920x1080 sound=off"
        );
    }

    #[test]
    fn a_long_connection_keeps_few_figures() {
        let mut s = Spread::default();
        for v in 0..200_000 {
            s.add(v);
        }
        assert_eq!(s.range, Some((0, 199_999)));
        assert!(s.counts.len() < 3000, "{}", s.counts.len());
        assert_eq!(s.median(), 99_900);
        s.add(u32::MAX);
        assert_eq!(s.range, Some((0, u32::MAX)));

        let mut sizes = Shares::default();
        for w in 0..100 {
            sizes.add(Size(w, 1));
        }
        assert_eq!((sizes.seconds.len(), sizes.other), (SHARES_MAX, 92));
    }
}
