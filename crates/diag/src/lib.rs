//! An opt-in log (`WS_DIAG`) for chasing freezes and unexpected keyframes.

pub mod audio_latency;

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Lines waiting for the writer thread.
const QUEUE: usize = 16 * 1024;

struct Sink {
    lines: SyncSender<String>,
    path: PathBuf,
    /// Lines lost to a full queue since the writer thread last reported them.
    dropped: Arc<AtomicU64>,
}

impl Sink {
    /// Queues a line for the writer thread, or counts it as dropped: logging never waits for the
    /// disk, so it can't cause the stalls it is there to find.
    fn push(&self, line: String) {
        match self.lines.try_send(line) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

static SINK: OnceLock<Option<Sink>> = OnceLock::new();

fn sink() -> Option<&'static Sink> {
    SINK.get_or_init(open).as_ref()
}

/// Whether diagnostics are on.
pub fn enabled() -> bool {
    sink().is_some()
}

/// Where the log goes, when diagnostics are on.
pub fn path() -> Option<PathBuf> {
    sink().map(|s| s.path.clone())
}

/// Writes one line.
pub fn write(kind: &str, args: std::fmt::Arguments<'_>) {
    let Some(sink) = sink() else { return };
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    sink.push(line(wall, ws_proto::mono_now(), kind, args));
}

/// One log line: Unix milliseconds, milliseconds since the process started, kind, details.
/// `web/test/hardware/diaglog.mjs` reads this format.
fn line(wall_ms: u128, mono_us: u64, kind: &str, args: std::fmt::Arguments<'_>) -> String {
    let mono = mono_us as f64 / 1000.0;
    let mut line = String::with_capacity(128);
    let _ = write!(line, "{wall_ms} {mono:.3} {kind} {args}");
    line
}

/// Logs a diagnostic line: `diag!`.
#[macro_export]
macro_rules! diag {
    ($kind:expr, $($arg:tt)*) => {
        if $crate::enabled() {
            $crate::write($kind, format_args!($($arg)*));
        }
    };
}

/// Where `WS_DIAG` or the marker file asks for the log.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// A new file next to the exe, or in the temp folder if that isn't writable.
    NextToExe,
    File(PathBuf),
}

/// What `WS_DIAG`'s value asks for; `None` is off. The variable goes first: `0` or an empty value
/// is off even with the marker file there, which only counts when the variable is not set.
fn target(value: Option<&OsStr>, marker: impl FnOnce() -> bool) -> Option<Target> {
    match value {
        Some(v) if v.is_empty() || v == "0" => None,
        Some(v) if v == "1" => Some(Target::NextToExe),
        Some(v) => Some(Target::File(v.into())),
        None => marker().then_some(Target::NextToExe),
    }
}

/// The writer thread: writes the queued lines to `out` until the queue closes, and how many were
/// dropped whenever it has been quiet for a while.
fn write_lines(rx: Receiver<String>, out: &mut impl Write, dropped: &AtomicU64) {
    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                while let Ok(line) = rx.try_recv() {
                    let _ = writeln!(out, "{line}");
                }
                let _ = out.flush();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = out.flush();
                let dropped = dropped.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let _ = writeln!(out, "- - diag_dropped lines={dropped}");
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn open() -> Option<Sink> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from));
    let target = target(std::env::var_os("WS_DIAG").as_deref(), || {
        exe_dir
            .as_ref()
            .is_some_and(|d| d.join("ws-diag.on").exists())
    })?;
    let (file, path) = match target {
        Target::NextToExe => {
            let name = format!(
                "ws-diag-{}.log",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            );
            exe_dir
                .map(|d| d.join(&name))
                .into_iter()
                .chain([std::env::temp_dir().join(&name)])
                .find_map(|p| std::fs::File::create(&p).ok().map(|f| (f, p)))?
        }
        Target::File(p) => (std::fs::File::create(&p).ok()?, p),
    };
    let (tx, rx) = mpsc::sync_channel::<String>(QUEUE);
    let dropped = Arc::new(AtomicU64::new(0));
    let reported = dropped.clone();
    std::thread::Builder::new()
        .name("ws-diag".into())
        .spawn(move || {
            let mut out = std::io::BufWriter::with_capacity(256 * 1024, file);
            write_lines(rx, &mut out, &reported);
        })
        .ok()?;
    Some(Sink {
        lines: tx,
        path,
        dropped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(queue: usize) -> (Sink, Receiver<String>) {
        let (lines, rx) = mpsc::sync_channel(queue);
        let sink = Sink {
            lines,
            path: PathBuf::new(),
            dropped: Arc::default(),
        };
        (sink, rx)
    }

    /// `web/test/hardware/diaglog.mjs` splits a line on these single spaces, and takes the first
    /// two fields as numbers.
    #[test]
    fn a_line_is_wall_time_run_time_kind_and_details() {
        let l = line(
            1_762_650_000_123,
            1_234_567,
            "frame",
            format_args!("idx={} idr={}", 7, true),
        );
        assert_eq!(l, "1762650000123 1234.567 frame idx=7 idr=true");
        // Whole milliseconds keep their decimals, and a line may have no details.
        assert_eq!(line(5, 2_000, "mark", format_args!("")), "5 2.000 mark ");
    }

    #[test]
    fn the_variable_decides_before_the_marker_file() {
        let on = |value: Option<&str>, marker| target(value.map(OsStr::new), || marker);
        assert_eq!(on(None, false), None);
        assert_eq!(on(None, true), Some(Target::NextToExe));
        for marker in [false, true] {
            assert_eq!(on(Some(""), marker), None);
            assert_eq!(on(Some("0"), marker), None);
            assert_eq!(on(Some("1"), marker), Some(Target::NextToExe));
            assert_eq!(
                on(Some("logs/a.log"), marker),
                Some(Target::File("logs/a.log".into()))
            );
        }
    }

    #[test]
    fn a_full_queue_drops_lines_and_says_how_many() {
        let (sink, rx) = sink(2);
        for l in ["a", "b", "c", "d", "e"] {
            sink.push(l.into());
        }
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 3);
        let dropped = sink.dropped.clone();
        let writer = std::thread::spawn(move || {
            let mut log = Vec::new();
            write_lines(rx, &mut log, &dropped);
            log
        });
        // The count goes back to zero as it is reported, half a second into the quiet.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while sink.dropped.load(Ordering::Relaxed) > 0 {
            assert!(std::time::Instant::now() < deadline, "never reported");
            std::thread::sleep(Duration::from_millis(10));
        }
        sink.push("f".into());
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 0);
        // Closes the queue, which ends the writer once it has written what is left.
        drop(sink);
        let log = String::from_utf8(writer.join().unwrap()).unwrap();
        assert_eq!(log, "a\nb\n- - diag_dropped lines=3\nf\n");
    }

    #[test]
    fn a_line_after_the_writer_has_gone_is_not_counted_as_dropped() {
        let (sink, rx) = sink(1);
        drop(rx);
        sink.push("a".into());
        assert_eq!(sink.dropped.load(Ordering::Relaxed), 0);
    }
}
