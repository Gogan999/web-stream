//! What str0m's bandwidth probes found, for the ordinary log (GOAL-50 G-D57).
//!
//! A restart of the estimator ([`crate::recover`]) that gets no answer looks the same from outside
//! whether no probe went out, none came back, or str0m threw the results away because the packets
//! arrived in a bunch. Only str0m knows, and it says so only in its trace lines. So [`listener`]
//! takes those in, and [`ProbeLog`] adds them up for each connection. Nothing here changes a rate.
//!
//! # Listening
//!
//! [`listener`] is a layer with a filter of its own: it wants the events of three modules of str0m
//! and leaves the filter of the ordinary log alone, which does not get to see them. What else str0m
//! traces, each packet for one, stays disabled at its callsite. Of the three, two speak only when a
//! probe starts or gets a result. The third speaks up to three times for each group of packets the
//! browser reports, and [`Line`] gives up on what does not matter at the first few letters, before
//! any number is formatted. Nothing is allocated for a line. `session::sim::tests::cost` measures
//! what this takes.
//!
//! The lines do not say which connection they belong to. But str0m writes them on the thread that
//! calls into it, so [`ProbeLog::listen`] puts out an ear on that thread for as long as the call
//! takes. There is no lock, and a line that comes while no connection listens is not counted.
//!
//! # What is not known
//!
//! The text is str0m 0.24.1's and may change with it. A figure is `missing` in the log, and not 0,
//! when
//!
//! - no line of its kind was understood on this connection yet: the first count of 0 is only
//!   believed once str0m was heard to talk about such things at all;
//! - one could not be read in the time the figure is about.
//!
//! str0m does not say which probe a result is for. The counts of probes sent and rejected do not
//! need that, as there is one line for each. [`ProbeLog::measured`] and [`ProbeLog::rejected`] work
//! out the rest from the order, the rates and the times, and can take one of two probes sent
//! together for the other.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Debug, Display, Write};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use str0m::net::Protocol;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// The modules of str0m that say something about probes and the delay.
const TARGETS: [&str; 3] = [
    "str0m::pacer::leaky",
    "str0m::bwe_::probe::estimator",
    "str0m::bwe_::delay::trendline",
];
const PROBE_START: &str = "Probe start";
const PROBE_RESULT: &str = "Probe result";
const HYPOTHESIS: &str = "TrendLineEstimator: Setting hypothesis to ";
/// str0m rejects a probe whose packets came in at over twice the rate they went out at.
const BUNCHED: &str = "invalid receive/send ratio (";
/// The same when all of them came in at once, so that there is no rate.
const ALL_AT_ONCE: &str = "recv interval invalid (0ns)";
/// It rejects one of which fewer than 4 packets were reported as received, and says how many.
const TOO_SMALL: &str = "cluster too small";
/// The other reasons str0m gives for rejecting a probe, and the word for each in the log.
const REASONS: [(&str, &str); 7] = [
    ("insufficient packets", "insufficient_packets"),
    ("insufficient bytes", "insufficient_bytes"),
    ("send interval too long", "send_interval_too_long"),
    ("send interval invalid", "send_interval_invalid"),
    ("recv interval invalid", "recv_interval_too_long"),
    ("invalid data size", "invalid_data_size"),
    ("missing timing info", "missing_timing_info"),
];
/// More lines than one call into str0m can bring.
const SAID_MAX: usize = 64;
/// Probes looked back on; str0m itself keeps 20.
const PROBES_MAX: usize = 64;
/// str0m sends a probe for this long, one after another.
const PROBE_TIME: Duration = Duration::from_millis(15);
/// It gives up on one this long after its last packet.
const GIVE_UP_AFTER: Duration = Duration::from_secs(1);
/// A probe this old has no rejection to come any more.
const SETTLED_AFTER: Duration = Duration::from_secs(3);
/// How long after connecting the line about the first probes comes.
const OPENING: Duration = Duration::from_secs(3);
/// The least time between two of the regular lines.
const LINE_GAP: Duration = Duration::from_secs(60);
/// How long the smallest round trip counts, as in [`crate::recover`].
const RTT_MIN_FOR: Duration = Duration::from_secs(120);

/// Why str0m threw a probe's result away.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Rejection {
    /// Its packets came in at this many times the rate they went out at.
    Bunched(f32),
    AllAtOnce,
    /// So many of its packets were reported as received, if that could be read. None at all is what
    /// it looks like when no feedback comes.
    TooSmall(Option<u32>),
    Other(&'static str),
}

impl Rejection {
    fn is_bunched(self) -> bool {
        matches!(self, Self::Bunched(_) | Self::AllAtOnce)
    }
}

impl Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Bunched(ratio) => write!(f, "bunched:{ratio:.2}"),
            Self::AllAtOnce => f.write_str("bunched:all_at_once"),
            Self::TooSmall(received) => write!(f, "cluster_too_small:{}", Known(*received)),
            Self::Other(why) => f.write_str(why),
        }
    }
}

/// The kinds of lines, for keeping apart which were understood.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Start,
    Result,
    Hypothesis,
}

/// Something str0m said.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Said {
    /// A probe goes out at this rate; `opening` if it is a start-up probe or follows one.
    Probe { kbps: u32, opening: bool },
    /// What one of them measured so far, in kb/s.
    Measured(u32),
    /// One of them measured nothing in the end.
    Rejected(Rejection),
    /// The delay rises, or it no longer does.
    Overuse(bool),
    /// A line of this kind, but not as str0m 0.24.1 writes it.
    Unclear(Kind),
}

/// Text on the stack; what does not fit is an error.
struct Text<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    fn new() -> Self {
        Self {
            bytes: [0; N],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).unwrap_or_default()
    }
}

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        let room = self.bytes.get_mut(self.len..end).ok_or(fmt::Error)?;
        room.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

/// Takes a line's message, and gives up as soon as it can't be one that matters.
struct Message(Text<64>);

impl Write for Message {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write_str(s)?;
        let text = self.0.as_str();
        [PROBE_START, PROBE_RESULT, HYPOTHESIS]
            .iter()
            .any(|known| known.starts_with(text) || text.starts_with(known))
            .then_some(())
            .ok_or(fmt::Error)
    }
}

/// Takes what str0m says of a probe. It gives up at the figures of a rejection that has none we
/// want, which are then never formatted: str0m can't write a size of 0 bytes without a panic, and
/// as long as nobody listened it did not have to.
struct Detail(Text<320>);

impl Write for Detail {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.write_str(s)?;
        let text = self.0.as_str();
        if REASONS.iter().any(|(says, _)| text.starts_with(says)) && !text.starts_with("recv") {
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// One of str0m's lines, as it is taken in.
struct Line {
    message: Message,
    config: Detail,
    result: Detail,
}

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        // An error means that the text is not wanted or too long; what there is of it decides.
        let _ = match field.name() {
            "message" => write!(self.message, "{value:?}"),
            "config" => write!(self.config, "{value:?}"),
            "result" => write!(self.result, "{value:?}"),
            _ => Ok(()),
        };
    }
}

/// The rest of `text` after the first `start` in it.
fn after<'a>(text: &'a str, start: &str) -> Option<&'a str> {
    text.split_once(start).map(|(_, rest)| rest)
}

fn kbps_of(bps: f64) -> Option<u32> {
    (bps.is_finite() && bps >= 0.0).then_some((bps / 1000.0).round() as u32)
}

/// `12.345Mbit/s` and the like, as str0m writes a rate, in kb/s.
fn rate(text: &str) -> Option<u32> {
    let number = text.strip_suffix("bit/s")?;
    let (number, factor) = match number.chars().last()? {
        'k' => (&number[..number.len() - 1], 1e3),
        'M' => (&number[..number.len() - 1], 1e6),
        'G' => (&number[..number.len() - 1], 1e9),
        'T' => (&number[..number.len() - 1], 1e12),
        _ => (number, 1.0),
    };
    kbps_of(number.parse::<f64>().ok()? * factor)
}

fn read_start(config: &str) -> Option<Said> {
    let bps = after(config, "target_bitrate: Bitrate(")?
        .split_once(')')?
        .0;
    let kind = after(config, "kind: ")?;
    Some(Said::Probe {
        kbps: kbps_of(bps.parse().ok()?)?,
        opening: kind.starts_with("Initial") || kind.starts_with("Exponential"),
    })
}

fn read_result(result: &str) -> Option<Said> {
    if let Some(bps) = result.strip_prefix("estimate=") {
        return rate(bps).map(Said::Measured);
    }
    let rejection = if let Some(ratio) = result.strip_prefix(BUNCHED) {
        let ratio = ratio.split_once(" > ")?.0.parse().ok()?;
        Rejection::Bunched(ratio)
    } else if result == ALL_AT_ONCE {
        Rejection::AllAtOnce
    } else if let Some(figures) = result.strip_prefix(TOO_SMALL) {
        let received = figures
            .strip_prefix(" (")
            .and_then(|figures| figures.split_once(" < "));
        Rejection::TooSmall(received.and_then(|(n, _)| n.parse().ok()))
    } else {
        let (_, why) = REASONS.iter().find(|(says, _)| result.starts_with(says))?;
        Rejection::Other(why)
    };
    Some(Said::Rejected(rejection))
}

/// What a line says; `None` if it is about something else.
fn read(message: &str, config: &str, result: &str) -> Option<Said> {
    if message == PROBE_START {
        return Some(read_start(config).unwrap_or(Said::Unclear(Kind::Start)));
    }
    if message == PROBE_RESULT {
        return Some(read_result(result).unwrap_or(Said::Unclear(Kind::Result)));
    }
    Some(match message.strip_prefix(HYPOTHESIS)? {
        "overuse" => Said::Overuse(true),
        "normal" | "underuse" => Said::Overuse(false),
        _ => Said::Unclear(Kind::Hypothesis),
    })
}

thread_local! {
    /// What was said since the connection that is calling into str0m on this thread began to listen.
    static EAR: RefCell<Option<Vec<Said>>> = const { RefCell::new(None) };
}

struct Listener;

fn is_wanted(meta: &Metadata<'_>) -> bool {
    meta.is_event() && TARGETS.contains(&meta.target())
}

impl<S: Subscriber> Layer<S> for Listener {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if !EAR.with_borrow(Option::is_some) {
            return;
        }
        let mut line = Line {
            message: Message(Text::new()),
            config: Detail(Text::new()),
            result: Detail(Text::new()),
        };
        event.record(&mut line);
        let Some(said) = read(
            line.message.0.as_str(),
            line.config.0.as_str(),
            line.result.0.as_str(),
        ) else {
            return;
        };
        EAR.with_borrow_mut(|ear| {
            if let Some(all) = ear.as_mut().filter(|all| all.len() < SAID_MAX) {
                all.push(said);
            }
        });
    }
}

/// The layer that takes in what str0m says about its probes, with its own filter. Without it in the
/// program's subscriber the probe figures in the log are `missing`.
pub fn listener<S>() -> impl Layer<S> + Send + Sync + 'static
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    Listener.with_filter(filter_fn(is_wanted).with_max_level_hint(LevelFilter::TRACE))
}

/// A figure, or `missing` if it is not known.
struct Known<T>(Option<T>);

impl<T: Display> Display for Known<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.0 {
            Some(v) => v.fmt(f),
            None => f.write_str("missing"),
        }
    }
}

/// `none` if there is none, though that much is known.
struct OrNone<T>(Option<T>);

impl<T: Display> Display for OrNone<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.0 {
            Some(v) => v.fmt(f),
            None => f.write_str("none"),
        }
    }
}

/// How many lines of each kind could not be read, or whether any was.
#[derive(Debug, Default, Clone, Copy)]
struct ByKind<T> {
    start: T,
    result: T,
    hypothesis: T,
}

impl<T> ByKind<T> {
    fn of(&mut self, kind: Kind) -> &mut T {
        match kind {
            Kind::Start => &mut self.start,
            Kind::Result => &mut self.result,
            Kind::Hypothesis => &mut self.hypothesis,
        }
    }
}

/// Some figures, without keeping them all.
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

    /// The figure that `percent` of them do not exceed, to three digits.
    fn percentile(&self, percent: u64) -> u32 {
        let all: u64 = self.counts.values().map(|n| u64::from(*n)).sum();
        let wanted = (all * percent).div_ceil(100);
        let mut seen = 0;
        for (&v, &n) in &self.counts {
            seen += u64::from(n);
            if seen >= wanted {
                return v;
            }
        }
        0
    }

    /// The least, the median and either the most or the 95th percentile.
    fn show(&self, last: impl Fn(&Self, u32) -> u32) -> Known<String> {
        Known(self.range.map(|(least, most)| {
            // The percentiles are rounded down, and must not come out below the least.
            let median = self.percentile(50).max(least);
            format!("{least}/{median}/{}", last(self, most).max(least))
        }))
    }
}

/// A probe that went out.
#[derive(Debug, Clone, Copy)]
struct Probe {
    at: Instant,
    kbps: u32,
    opening: bool,
    /// What it measured, by the last word on it.
    measured: Option<u32>,
    rejected: Option<Rejection>,
    /// The estimator it belongs to was thrown away, so no more is heard of it.
    gone: bool,
    /// Its measurement is in the totals.
    counted: bool,
}

impl Probe {
    fn is_open(&self) -> bool {
        self.rejected.is_none() && !self.gone && !self.counted
    }

    /// Whether it can have measured that much. No probe comes in faster than it was sent, but for the
    /// timers, which may be a little early.
    fn fits(&self, kbps: u32) -> bool {
        u64::from(kbps) * 100 <= u64::from(self.kbps) * 115
    }
}

/// Some time of a connection, added up.
#[derive(Debug, Clone, Default)]
struct Totals {
    seconds: u32,
    overuse: u32,
    probes: u32,
    measured: u32,
    bunched: u32,
    otherwise: u32,
    highest: Option<u32>,
    sent_kbps: Spread,
    /// What the round trip was over the smallest of the last two minutes.
    over_min_ms: Spread,
}

/// [`Totals`] with what is known of them, as the `name=value` figures of a line.
struct Summary<'a> {
    totals: &'a Totals,
    known: ByKind<bool>,
}

impl Display for Summary<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (t, known) = (self.totals, self.known);
        let result = |n: u32| Known(known.result.then_some(n));
        write!(
            f,
            "seconds={} overuse={} probes={} measured={} bunched={} rejected_otherwise={} \
             highest_kbps={} sent_kbps={} rtt_over_min_ms={}",
            t.seconds,
            Known(known.hypothesis.then_some(t.overuse)),
            Known(known.start.then_some(t.probes)),
            // Which probe a result is for takes knowing the probes.
            Known((known.start && known.result).then_some(t.measured)),
            result(t.bunched),
            result(t.otherwise),
            Known(known.result.then_some(OrNone(t.highest))),
            t.sent_kbps.show(|_, most| most),
            t.over_min_ms.show(|all, _| all.percentile(95)),
        )
    }
}

/// What the probes since a restart of the estimator found, up to now.
#[derive(Debug, Clone, Copy)]
struct Since {
    /// The number of the first probe that counts.
    first: u64,
    unclear: ByKind<u32>,
    rejected: u32,
    highest: Option<u32>,
    first_rejection: Option<Rejection>,
}

/// [`Since`], ready for the log.
#[derive(Debug, Default)]
pub struct Found {
    probes: Option<u32>,
    measured: Option<u32>,
    rejected: Option<u32>,
    highest: Option<Option<u32>>,
    first_rejection: Option<Option<Rejection>>,
}

impl Found {
    pub fn probes(&self) -> impl Display {
        Known(self.probes)
    }

    pub fn measured(&self) -> impl Display {
        Known(self.measured)
    }

    pub fn rejected(&self) -> impl Display {
        Known(self.rejected)
    }

    pub fn highest_kbps(&self) -> impl Display {
        Known(self.highest.map(OrNone))
    }

    pub fn first_rejection(&self) -> impl Display {
        Known(self.first_rejection.map(OrNone))
    }
}

/// What the line about the first seconds needs.
#[derive(Debug)]
struct Opening {
    connected: Instant,
    /// str0m's estimate as it is and the averaged one, at each report.
    estimates: Vec<(Option<u32>, Option<u32>)>,
}

/// What one stats report says.
#[derive(Debug, Clone, Copy)]
pub struct Report {
    pub now: Instant,
    /// str0m's own estimate, in bits per second.
    pub estimate: Option<u64>,
    /// Of a packet acknowledged since the last report.
    pub rtt: Option<Duration>,
    /// Media bytes sent since the connection was made.
    pub sent: u64,
    /// How the browser is reached.
    pub path: Option<(Protocol, SocketAddr)>,
}

/// The lines a report leads to.
#[derive(Debug, Default)]
pub struct Lines {
    pub opening: Option<String>,
    pub minute: Option<String>,
}

/// What str0m said about the probes of one connection.
#[derive(Debug, Default)]
pub struct ProbeLog {
    /// Lent to [`EAR`] during a call, so that it is allocated once.
    said: Vec<Said>,
    /// The latest probes, oldest first, and how many there were in all.
    probes: VecDeque<Probe>,
    started: u64,
    /// The kinds of lines understood so far, and how many of each were not.
    understood: ByKind<bool>,
    unclear: ByKind<u32>,
    /// The latter when the minute began.
    minute_unclear: ByKind<u32>,
    minute: Totals,
    total: Totals,
    minute_since: Option<Instant>,
    restart: Option<Since>,
    opening: Option<Opening>,
    /// The line about the opening is written, or never will be.
    opened: bool,
    average: Option<u32>,
    path: Option<(Protocol, SocketAddr)>,
    /// The round trips of the last [`RTT_MIN_FOR`].
    rtts: VecDeque<(Instant, Duration)>,
    /// The bytes sent at the last report.
    sent: Option<(Instant, u64)>,
}

impl ProbeLog {
    /// Calls into str0m at `now`, and takes in what it says of its probes meanwhile.
    pub fn listen<T>(&mut self, now: Instant, call: impl FnOnce() -> T) -> T {
        let before = EAR.replace(Some(std::mem::take(&mut self.said)));
        let out = call();
        self.said = EAR.replace(before).unwrap_or_default();
        if !self.said.is_empty() {
            let mut said = std::mem::take(&mut self.said);
            self.hear(&said, now);
            said.clear();
            self.said = said;
        }
        out
    }

    /// Takes in what was said during one call.
    fn hear(&mut self, said: &[Said], now: Instant) {
        // The last probe that got a result in this call.
        let mut last = None;
        for &said in said {
            let kind = match said {
                Said::Unclear(kind) => {
                    *self.unclear.of(kind) += 1;
                    continue;
                }
                Said::Probe { kbps, opening } => {
                    self.minute.probes += 1;
                    self.started += 1;
                    if self.probes.len() == PROBES_MAX {
                        self.probes.pop_front();
                    }
                    self.probes.push_back(Probe {
                        at: now,
                        kbps,
                        opening,
                        measured: None,
                        rejected: None,
                        gone: false,
                        counted: false,
                    });
                    Kind::Start
                }
                Said::Measured(kbps) => {
                    self.minute.highest = self.minute.highest.max(Some(kbps));
                    if let Some(since) = &mut self.restart {
                        since.highest = since.highest.max(Some(kbps));
                    }
                    last = self.measured(kbps, now, last);
                    Kind::Result
                }
                Said::Rejected(why) => {
                    if why.is_bunched() {
                        self.minute.bunched += 1;
                    } else {
                        self.minute.otherwise += 1;
                    }
                    if let Some(since) = &mut self.restart {
                        since.rejected += 1;
                        since.first_rejection.get_or_insert(why);
                    }
                    self.rejected(why, now);
                    Kind::Result
                }
                Said::Overuse(rises) => {
                    self.minute.overuse += u32::from(rises);
                    Kind::Hypothesis
                }
            };
            *self.understood.of(kind) = true;
        }
    }

    /// Books a measurement to a probe, and returns which; `last` is the one the measurement before it
    /// in the same call went to.
    ///
    /// Probes go out one after the other, and str0m names those a report is about in that order. So
    /// the result is for the last one that has one or for one after it, and not for one too slow for
    /// it or too recent to have come back. The first of those without a result gets it. That may be
    /// one too far, as str0m says more than once what a probe measured while its packets come in; if
    /// the probe is rejected later, that is put right.
    fn measured(&mut self, kbps: u32, now: Instant, last: Option<usize>) -> Option<usize> {
        let rtt_min = self.rtt_min().unwrap_or_default();
        let from = match last {
            Some(last) => last + 1,
            None => self
                .probes
                .iter()
                .rposition(|p| p.is_open() && p.measured.is_some())
                .unwrap_or(0),
        };
        let can_be = |p: &Probe| p.is_open() && p.fits(kbps) && p.at + rtt_min <= now;
        let probes = || self.probes.iter().enumerate().skip(from);
        let found = probes()
            .find(|(_, p)| can_be(p) && p.measured.is_none())
            .or_else(|| probes().rfind(|(_, p)| can_be(p)))
            .map(|(i, _)| i);
        if let Some(i) = found {
            self.probes[i].measured = Some(kbps);
        }
        found.or(last)
    }

    /// Books a rejection to a probe.
    ///
    /// It comes a second after the probe's last packet, which tells apart even two that were sent
    /// together, if each took as long as it should. If the one it points to has a measurement and a
    /// neighbour has none, one of the two is booked wrong, and the rates say which it can be.
    fn rejected(&mut self, why: Rejection, now: Instant) {
        let Some(ended) = now.checked_sub(GIVE_UP_AFTER) else {
            return;
        };
        let mut end = None;
        let mut nearest: Option<(Duration, usize)> = None;
        for (i, p) in self.probes.iter().enumerate().filter(|(_, p)| !p.gone) {
            let own = end.map_or(p.at, |end: Instant| end.max(p.at)) + PROBE_TIME;
            end = Some(own);
            let off = if own > ended {
                own - ended
            } else {
                ended - own
            };
            if p.is_open() && p.at <= ended && nearest.is_none_or(|(least, _)| off < least) {
                nearest = Some((off, i));
            }
        }
        let Some((_, mut found)) = nearest else {
            return;
        };
        let silent = self
            .probes
            .iter()
            .position(|p| p.is_open() && p.at <= ended && p.measured.is_none());
        if let (Some(kbps), Some(silent)) = (self.probes[found].measured, silent) {
            if self.probes[silent].fits(kbps) {
                self.probes[silent].measured = Some(kbps);
                self.probes[found].measured = None;
            } else {
                found = silent;
            }
        }
        self.probes[found].rejected = Some(why);
    }

    /// The estimator starts over: it forgets the probes under way.
    pub fn reset(&mut self) {
        for p in &mut self.probes {
            p.gone = true;
        }
    }

    /// It does so because its estimate collapsed; [`ProbeLog::take_found`] says what the probes after
    /// this found.
    pub fn restarted(&mut self) {
        self.reset();
        self.restart = Some(Since {
            first: self.started,
            unclear: self.unclear,
            rejected: 0,
            highest: None,
            first_rejection: None,
        });
    }

    /// What of the lines since `unclear` was counted can be relied on.
    fn known(&self, unclear: ByKind<u32>) -> ByKind<bool> {
        ByKind {
            start: self.understood.start && self.unclear.start == unclear.start,
            result: self.understood.result && self.unclear.result == unclear.result,
            hypothesis: self.understood.hypothesis && self.unclear.hypothesis == unclear.hypothesis,
        }
    }

    /// What was found since the last restart.
    pub fn take_found(&mut self) -> Found {
        let Some(since) = self.restart.take() else {
            return Found::default();
        };
        let known = self.known(since.unclear);
        let probes = self.started - since.first;
        let measured = self
            .probes
            .iter()
            .rev()
            .take(probes as usize)
            .filter(|p| p.measured.is_some() && p.rejected.is_none())
            .count();
        Found {
            probes: known.start.then_some(probes as u32),
            measured: (known.start && known.result).then_some(measured as u32),
            rejected: known.result.then_some(since.rejected),
            highest: known.result.then_some(since.highest),
            first_rejection: known.result.then_some(since.first_rejection),
        }
    }

    /// The connection came up, for the first time or again.
    pub fn connected(&mut self, now: Instant) {
        self.forget_link();
        self.sent = None;
        self.minute_since.get_or_insert(now);
        if !self.opened && self.opening.is_none() {
            self.opening = Some(Opening {
                connected: now,
                estimates: Vec::new(),
            });
        }
    }

    /// It may run over another network now, with another round trip.
    fn forget_link(&mut self) {
        self.rtts.clear();
        self.path = None;
    }

    /// str0m reports a new average of its estimate, in bits per second.
    pub fn average(&mut self, bps: u64) {
        self.average = Some((bps / 1000) as u32);
    }

    fn rtt_min(&self) -> Option<Duration> {
        self.rtts.iter().map(|(_, rtt)| *rtt).min()
    }

    /// Takes the stats report of a connection that is up.
    pub fn report(&mut self, r: &Report) -> Lines {
        if r.path.is_some() && self.path.is_some_and(|before| Some(before) != r.path) {
            self.forget_link();
        }
        self.path = r.path.or(self.path);
        while self
            .rtts
            .front()
            .is_some_and(|(at, _)| r.now.saturating_duration_since(*at) > RTT_MIN_FOR)
        {
            self.rtts.pop_front();
        }
        self.minute.seconds += 1;
        if let Some(rtt) = r.rtt {
            self.rtts.push_back((r.now, rtt));
            let over = rtt.saturating_sub(self.rtt_min().unwrap_or(rtt));
            self.minute.over_min_ms.add(over.as_millis() as u32);
        }
        if let Some((at, before)) = self.sent.replace((r.now, r.sent)) {
            let seconds = r.now.saturating_duration_since(at).as_secs_f64();
            if seconds > 0.0 {
                let bits = r.sent.saturating_sub(before) as f64 * 8.0;
                let kbps = kbps_of(bits / seconds).unwrap_or_default();
                self.minute.sent_kbps.add(kbps);
            }
        }
        self.settle(|p| r.now.saturating_duration_since(p.at) >= SETTLED_AFTER);
        Lines {
            opening: self.opening_line(r),
            minute: self.minute_line(r.now),
        }
    }

    /// Counts the measurements of the probes that are `over`. One is not counted before, as it can
    /// still be rejected.
    fn settle(&mut self, over: impl Fn(&Probe) -> bool) {
        for p in &mut self.probes {
            let measured = p.measured.is_some() && p.rejected.is_none();
            if measured && !p.counted && (p.gone || over(p)) {
                p.counted = true;
                self.minute.measured += 1;
            }
        }
    }

    fn opening_line(&mut self, r: &Report) -> Option<String> {
        let opening = self.opening.as_mut()?;
        let raw = r.estimate.map(|bps| (bps / 1000) as u32);
        opening.estimates.push((raw, self.average));
        if r.now.saturating_duration_since(opening.connected) < OPENING {
            return None;
        }
        let opening = self.opening.take()?;
        self.opened = true;
        // Nothing was left out yet, if all was read.
        let known = self.known(ByKind::default());
        let probes = self.probes.iter().filter(|p| p.opening).map(|p| {
            let result = match (p.rejected, p.measured) {
                (Some(why), _) => why.to_string(),
                (None, Some(kbps)) => kbps.to_string(),
                (None, None) if known.result => "open".into(),
                (None, None) => "missing".into(),
            };
            format!("{}>{result}", p.kbps)
        });
        let probes = known.start.then(|| list(probes));
        let (raw, averaged): (Vec<_>, Vec<_>) = opening.estimates.into_iter().unzip();
        let each = |all: Vec<Option<u32>>| list(all.into_iter().map(|v| Known(v).to_string()));
        Some(format!(
            "probes_kbps={} estimate_kbps={} averaged_kbps={}",
            Known(probes),
            each(raw),
            each(averaged)
        ))
    }

    fn minute_line(&mut self, now: Instant) -> Option<String> {
        let since = *self.minute_since.get_or_insert(now);
        if now.saturating_duration_since(since) < LINE_GAP {
            return None;
        }
        self.minute_since = Some(now);
        let known = self.known(self.minute_unclear);
        self.minute_unclear = self.unclear;
        let minute = std::mem::take(&mut self.minute);
        self.total.add(&minute);
        let totals = &minute;
        Some(Summary { totals, known }.to_string())
    }

    /// The connection is over: the figures of all of it, if it was ever up.
    pub fn ended(&mut self) -> Option<String> {
        self.settle(|_| true);
        let minute = std::mem::take(&mut self.minute);
        self.total.add(&minute);
        let totals = &std::mem::take(&mut self.total);
        // One that could not be read is missing from the sum.
        let known = self.known(ByKind::default());
        (totals.seconds > 0).then(|| Summary { totals, known }.to_string())
    }
}

/// Things with commas between them, or `none`.
fn list(all: impl Iterator<Item = String>) -> String {
    let all: Vec<String> = all.collect();
    if all.is_empty() {
        return "none".into();
    }
    all.join(",")
}

impl Totals {
    fn add(&mut self, minute: &Totals) {
        self.seconds += minute.seconds;
        self.overuse += minute.overuse;
        self.probes += minute.probes;
        self.measured += minute.measured;
        self.bunched += minute.bunched;
        self.otherwise += minute.otherwise;
        self.highest = self.highest.max(minute.highest);
        self.sent_kbps.merge(&minute.sent_kbps);
        self.over_min_ms.merge(&minute.over_min_ms);
    }
}

impl Spread {
    fn merge(&mut self, other: &Spread) {
        let Some((least, most)) = other.range else {
            return;
        };
        let (own_least, own_most) = self.range.unwrap_or((least, most));
        self.range = Some((own_least.min(least), own_most.max(most)));
        for (&v, &n) in &other.counts {
            *self.counts.entry(v).or_default() += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    /// Text that comes out as it is, as str0m's own values do in its lines.
    struct Says<'a>(&'a str);

    impl Debug for Says<'_> {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    fn config(bps: &str, kind: &str) -> String {
        format!(
            "ProbeClusterConfig {{ cluster: TwccClusterId(1), target_bitrate: Bitrate({bps}), \
             target_duration: 15ms, min_packet_count: 5, min_probe_delta: 2ms, kind: {kind} }}"
        )
    }

    /// str0m's lines, written as it writes them.
    fn start(bps: &str, kind: &str) {
        let config = config(bps, kind);
        let config = Says(&config);
        tracing::trace!(target: "str0m::pacer::leaky", ?config, "Probe start");
    }

    fn result(text: &str) {
        let result = Says(text);
        tracing::trace!(target: "str0m::bwe_::probe::estimator", ?result, "Probe result");
    }

    fn hypothesis(new: &str) {
        tracing::trace!(
            target: "str0m::bwe_::delay::trendline",
            "TrendLineEstimator: Setting hypothesis to {new}"
        );
    }

    /// Runs under the listener, next to an ordinary log as the host's programs have it.
    fn heard<T>(run: impl FnOnce() -> T) -> T {
        let lines = tracing_subscriber::fmt::layer()
            .with_writer(std::io::sink)
            .with_filter(EnvFilter::new("info,str0m=warn"));
        let subscriber = tracing_subscriber::registry().with(lines).with(listener());
        tracing::subscriber::with_default(subscriber, run)
    }

    /// A connection with a clock of its own.
    struct Link {
        log: ProbeLog,
        start: Instant,
        sent: u64,
    }

    impl Link {
        fn new() -> Self {
            let start = Instant::now() + Duration::from_secs(10);
            let mut log = ProbeLog::default();
            log.connected(start);
            Self {
                log,
                start,
                sent: 0,
            }
        }

        /// str0m says something so many milliseconds after the start.
        fn at(&mut self, ms: u64, says: impl FnOnce()) {
            self.log
                .listen(self.start + Duration::from_millis(ms), says);
        }

        /// A report at that second, of 1 Mb/s sent since the last.
        fn report(&mut self, second: u64, rtt: Option<u64>) -> Lines {
            self.sent += 125_000;
            self.log.report(&Report {
                now: self.start + Duration::from_secs(second),
                estimate: Some(1_000_000 * second),
                rtt: rtt.map(Duration::from_millis),
                sent: self.sent,
                path: None,
            })
        }

        /// What the restart line has: probes, measured, rejected, highest and first rejection.
        fn found(&mut self) -> String {
            let f = self.log.take_found();
            format!(
                "{} {} {} {} {}",
                f.probes(),
                f.measured(),
                f.rejected(),
                f.highest_kbps(),
                f.first_rejection()
            )
        }

        fn opening(&mut self) -> String {
            let lines = (1..=3).filter_map(|second| self.report(second, None).opening);
            lines.collect()
        }
    }

    #[test]
    fn it_reads_the_lines_of_str0m() {
        let started = |bps, kind| read("Probe start", &config(bps, kind), "");
        for (kind, opening) in [
            ("Initial", true),
            ("Exponential", true),
            ("PeriodicAlr", false),
            ("LargeDrop", false),
        ] {
            assert_eq!(
                started("6981714.285714285", kind),
                Some(Said::Probe {
                    kbps: 6982,
                    opening
                })
            );
        }
        let ended = |result| read("Probe result", "", result);
        for (text, kbps) in [
            ("estimate=841.214kbit/s", 841),
            ("estimate=16.567Mbit/s", 16_567),
            ("estimate=1.250Gbit/s", 1_250_000),
            ("estimate=900bit/s", 1),
        ] {
            assert_eq!(ended(text), Some(Said::Measured(kbps)), "{text}");
        }
        for (text, why) in [
            (
                "invalid receive/send ratio (3.021 > 2.000)",
                Rejection::Bunched(3.021),
            ),
            ("recv interval invalid (0ns)", Rejection::AllAtOnce),
            (
                "recv interval invalid (1.2s)",
                Rejection::Other("recv_interval_too_long"),
            ),
            (
                "insufficient bytes (3.360kB < 4.500kB)",
                Rejection::Other("insufficient_bytes"),
            ),
            (
                "insufficient packets (3 < 4)",
                Rejection::Other("insufficient_packets"),
            ),
            ("cluster too small (0 < 4)", Rejection::TooSmall(Some(0))),
            ("cluster too small (3 < 4)", Rejection::TooSmall(Some(3))),
            // Still a rejection, only without the number.
            ("cluster too small", Rejection::TooSmall(None)),
        ] {
            assert_eq!(ended(text), Some(Said::Rejected(why)), "{text}");
        }
        for (new, rises) in [("overuse", true), ("normal", false), ("underuse", false)] {
            let line = format!("TrendLineEstimator: Setting hypothesis to {new}");
            assert_eq!(read(&line, "", ""), Some(Said::Overuse(rises)));
        }
    }

    #[test]
    fn it_ignores_other_lines_and_marks_changed_ones() {
        for other in [
            "",
            "Cleaned up stale probes",
            "Computed trend None",
            "Adaptive delay variation threshold changed to: 12.5",
            "Probe",
        ] {
            assert_eq!(read(other, "", ""), None, "{other}");
        }
        let changed = |kind| Some(Said::Unclear(kind));
        for config in ["", "Bitrate(5)", &config("fast", "Initial")] {
            assert_eq!(read("Probe start", config, ""), changed(Kind::Start));
        }
        for result in [
            "",
            "estimate=",
            "estimate=5 Mbps",
            "estimate=NaNbit/s",
            "invalid receive/send ratio (high)",
            "lost",
        ] {
            let said = read("Probe result", "", result);
            assert_eq!(said, changed(Kind::Result), "{result}");
        }
        assert_eq!(
            read("TrendLineEstimator: Setting hypothesis to over", "", ""),
            changed(Kind::Hypothesis)
        );
    }

    /// What was enabled for the listener must not make str0m write what it never had to before: a
    /// size of 0 bytes panics in str0m-proto 0.7.
    #[test]
    fn the_figures_of_a_rejection_are_not_formatted() {
        struct Empty;
        impl Display for Empty {
            fn fmt(&self, _: &mut fmt::Formatter) -> fmt::Result {
                panic!("formatted");
            }
        }
        heard(|| {
            let mut link = Link::new();
            link.log.restarted();
            link.at(0, || start("900000.0", "Initial"));
            link.at(1015, || {
                let result = format_args!("insufficient bytes ({} < {})", Empty, Empty);
                tracing::trace!(
                    target: "str0m::bwe_::probe::estimator", %result, "Probe result"
                );
                tracing::trace!(
                    target: "str0m::bwe_::delay::trendline", "Computed trend {}", Empty
                );
            });
            assert_eq!(link.found(), "1 0 1 none insufficient_bytes");
        });
    }

    /// None received and a few received are different faults. The number comes from str0m piece by
    /// piece, so the listener must not have given up before it.
    #[test]
    fn a_probe_without_feedback_shows_how_many_packets_came() {
        for received in [0, 3] {
            heard(|| {
                let mut link = Link::new();
                link.log.restarted();
                link.at(0, || start("900000.0", "Initial"));
                link.at(1015, || {
                    let result = format_args!("cluster too small ({} < {})", received, 4);
                    tracing::trace!(
                        target: "str0m::bwe_::probe::estimator", %result, "Probe result"
                    );
                });
                assert_eq!(
                    link.found(),
                    format!("1 0 1 none cluster_too_small:{received}")
                );
            });
        }
        let unread = Rejection::TooSmall(None);
        assert_eq!(unread.to_string(), "cluster_too_small:missing");
    }

    /// The values of a line that is disabled at its callsite are not even worked out.
    #[test]
    fn only_the_three_modules_are_enabled() {
        let worked_out = std::cell::Cell::new(0);
        let value = || {
            worked_out.set(worked_out.get() + 1);
            1
        };
        heard(|| {
            tracing::trace!(target: "str0m::pacer::leaky", v = value());
            tracing::trace!(target: "str0m::bwe_::probe::estimator", v = value());
            tracing::trace!(target: "str0m::bwe_::delay::trendline", v = value());
            assert_eq!(worked_out.take(), 3);
            tracing::trace!(target: "str0m::session", v = value());
            tracing::debug!(target: "str0m::session", v = value());
            tracing::trace!(target: "str0m::bwe_::loss_controller", v = value());
            tracing::trace!(target: "str0m::pacer", v = value());
            tracing::debug!(v = value());
            assert_eq!(worked_out.take(), 0);
        });
    }

    #[test]
    fn a_line_goes_to_the_connection_that_called_into_str0m() {
        heard(|| {
            let (mut one, mut two) = (Link::new(), Link::new());
            one.log.restarted();
            two.log.restarted();
            one.at(0, || start("900000.0", "Initial"));
            two.at(0, || start("5000000.0", "Initial"));
            // Of a connection that does not listen.
            start("7000000.0", "Initial");
            result("estimate=7.000Mbit/s");
            two.at(100, || result("estimate=4.900Mbit/s"));
            one.at(1015, || {
                result("invalid receive/send ratio (2.500 > 2.000)");
            });
            assert_eq!(one.found(), "1 0 1 none bunched:2.50");
            assert_eq!(two.found(), "1 1 0 4900 none");
        });
    }

    #[test]
    fn connections_on_two_threads_stay_apart() {
        let lines = tracing_subscriber::registry().with(listener());
        let both = tracing::Dispatch::new(lines);
        let run = |probes: u64| {
            tracing::dispatcher::with_default(&both, || {
                let mut link = Link::new();
                link.log.restarted();
                for i in 0..probes {
                    link.at(i, || start("900000.0", "Initial"));
                    std::thread::yield_now();
                }
                link.log.take_found().probes
            })
        };
        std::thread::scope(|scope| {
            let other = scope.spawn(|| run(300));
            assert_eq!(run(500), Some(500));
            assert_eq!(other.join().unwrap(), Some(300));
        });
    }

    #[test]
    fn without_a_listener_nothing_is_known() {
        let mut link = Link::new();
        link.log.restarted();
        link.at(0, || start("900000.0", "Initial"));
        assert_eq!(link.found(), "missing missing missing missing missing");
        assert_eq!(
            link.opening(),
            "probes_kbps=missing estimate_kbps=1000,2000,3000 \
             averaged_kbps=missing,missing,missing"
        );
        assert_eq!(
            link.log.ended().unwrap(),
            "seconds=3 overuse=missing probes=missing measured=missing bunched=missing \
             rejected_otherwise=missing highest_kbps=missing sent_kbps=1000/1000/1000 \
             rtt_over_min_ms=missing"
        );
    }

    #[test]
    fn a_line_that_can_not_be_read_makes_its_figures_missing_until_the_next_line() {
        heard(|| {
            let mut link = Link::new();
            link.at(0, || start("900000.0", "Initial"));
            link.at(100, || result("estimate=880.000kbit/s"));
            link.at(200, || hypothesis("overuse"));
            link.at(5000, || result("about 5 Mbit/s"));
            let mut minutes = (1..=120).filter_map(|second| link.report(second, Some(50)).minute);
            assert_eq!(
                minutes.next().unwrap(),
                "seconds=60 overuse=1 probes=1 measured=missing bunched=missing \
                 rejected_otherwise=missing highest_kbps=missing sent_kbps=1000/1000/1000 \
                 rtt_over_min_ms=0/0/0"
            );
            assert_eq!(
                minutes.next().unwrap(),
                "seconds=60 overuse=0 probes=0 measured=0 bunched=0 rejected_otherwise=0 \
                 highest_kbps=none sent_kbps=1000/1000/1000 rtt_over_min_ms=0/0/0"
            );
            assert_eq!(minutes.next(), None);
            // The sum has a gap.
            let whole = link.log.ended().unwrap();
            assert!(whole.contains("probes=1 measured=missing"), "{whole}");
        });
    }

    /// Two probes that go out together, as after each start of the estimator.
    #[test]
    fn a_result_goes_to_the_probe_it_can_be_from() {
        fn slow_and_fast(results: &[(u64, &[&str])]) -> String {
            heard(|| {
                let mut link = Link::new();
                link.at(0, || start("900000.0", "Initial"));
                link.at(0, || start("1800000.0", "Initial"));
                for (ms, all) in results {
                    link.at(*ms, || all.iter().for_each(|text| result(text)));
                }
                let line = link.opening();
                let probes = line.split_once(' ').unwrap().0;
                probes.strip_prefix("probes_kbps=").unwrap().to_string()
            })
        }
        let bunched = "invalid receive/send ratio (2.500 > 2.000)";
        assert_eq!(slow_and_fast(&[]), "900>missing,1800>missing");
        assert_eq!(
            slow_and_fast(&[(150, &["estimate=880.000kbit/s", "estimate=1.700Mbit/s"])]),
            "900>880,1800>1700"
        );
        // Too much for the first.
        assert_eq!(
            slow_and_fast(&[(150, &["estimate=1.673Mbit/s"]), (1015, &[bunched])]),
            "900>bunched:2.50,1800>1673"
        );
        // Either could have measured it, but the rejection comes when the first one's is due.
        assert_eq!(
            slow_and_fast(&[(150, &["estimate=500.000kbit/s"]), (1015, &[bunched])]),
            "900>bunched:2.50,1800>500"
        );
        assert_eq!(
            slow_and_fast(&[(150, &["estimate=500.000kbit/s"]), (1030, &[bunched])]),
            "900>500,1800>bunched:2.50"
        );
        // Said twice of the first.
        assert_eq!(
            slow_and_fast(&[
                (150, &["estimate=500.000kbit/s"]),
                (170, &["estimate=510.000kbit/s"]),
                (1030, &[bunched])
            ]),
            "900>500,1800>bunched:2.50"
        );
        assert_eq!(
            slow_and_fast(&[(1015, &[bunched]), (1030, &["recv interval invalid (0ns)"])]),
            "900>bunched:2.50,1800>bunched:all_at_once"
        );
        assert_eq!(
            slow_and_fast(&[(1015, &[bunched])]),
            "900>bunched:2.50,1800>open"
        );
    }

    #[test]
    fn a_restart_counts_only_what_came_after_it() {
        heard(|| {
            let mut link = Link::new();
            link.at(0, || start("900000.0", "Initial"));
            link.at(100, || result("estimate=880.000kbit/s"));
            link.at(5000, || start("5000000.0", "PeriodicAlr"));
            link.log.restarted();
            assert_eq!(link.found(), "0 0 0 none none", "no probe went out");
            link.log.restarted();
            link.at(5100, || {
                start("300000.0", "Initial");
                start("600000.0", "Initial");
            });
            link.at(5200, || result("estimate=590.000kbit/s"));
            link.at(6115, || result("cluster too small (0 < 4)"));
            assert_eq!(link.found(), "2 1 1 590 cluster_too_small:0");
            assert_eq!(link.found(), "missing missing missing missing missing");
        });
    }

    #[test]
    fn the_round_trip_is_compared_with_the_smallest_of_the_last_two_minutes() {
        let mut link = Link::new();
        let mut minutes = Vec::new();
        for second in 1..=300 {
            let rtt = match second {
                1..=60 => 50,
                61..=119 => 90,
                120 => 200,
                _ => 80,
            };
            // Every tenth report comes without feedback.
            let rtt = (second % 10 != 0 || second == 120).then_some(rtt);
            minutes.extend(link.report(second, rtt).minute);
        }
        let over: Vec<_> = minutes
            .iter()
            .map(|m| m.split_once("rtt_over_min_ms=").unwrap().1)
            .collect();
        assert_eq!(over, ["0/0/0", "40/40/40", "30/30/30", "0/0/0", "0/0/0"]);
    }

    #[test]
    fn a_connection_that_never_came_up_has_no_line() {
        assert_eq!(ProbeLog::default().ended(), None);
    }
}
