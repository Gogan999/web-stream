//! The ordinary log of the programs that host.
//!
//! `RUST_LOG` picks what is in it, or [`DEFAULT_FILTER`] when that is not set or can't be read. Next
//! to the log runs [`ws_transport::probe_listener`], which takes figures out of some of str0m's trace
//! lines for the log's lines about bandwidth probes. Each of the two has a filter of its own, so
//! neither changes what the other gets: those trace lines are in the log only if `RUST_LOG` asks for
//! them, and the figures come whatever it says.

use tracing::Subscriber;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

const DEFAULT_FILTER: &str = "info,str0m=warn";

/// Starts the program's log, written as `lines` has it: a [`tracing_subscriber::fmt::layer`].
pub fn init(lines: impl Layer<Registry> + Send + Sync + 'static) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| DEFAULT_FILTER.into());
    let most = filter.max_level_hint();
    subscriber(lines, filter).init();
    log::set_max_level(level_for_log(most));
}

fn subscriber(
    lines: impl Layer<Registry> + Send + Sync + 'static,
    filter: EnvFilter,
) -> impl Subscriber + Send + Sync + 'static {
    tracing_subscriber::registry()
        .with(lines.with_filter(filter))
        .with(ws_transport::probe_listener())
}

/// How much the libraries that use the `log` crate need to say: no more than the log's filter lets
/// through. By itself tracing would ask them for everything now, as the listener wants trace lines,
/// and SCTP and DTLS have some for each packet.
fn level_for_log(most: Option<LevelFilter>) -> log::LevelFilter {
    match most {
        Some(LevelFilter::OFF) => log::LevelFilter::Off,
        Some(LevelFilter::ERROR) => log::LevelFilter::Error,
        Some(LevelFilter::WARN) => log::LevelFilter::Warn,
        Some(LevelFilter::INFO) => log::LevelFilter::Info,
        Some(LevelFilter::DEBUG) => log::LevelFilter::Debug,
        _ => log::LevelFilter::Trace,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl Write for Written {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What the log has of a few lines with this filter.
    fn log_of(filter: &str) -> Vec<String> {
        let written = Written::default();
        let to = written.clone();
        let lines = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(move || to.clone());
        tracing::subscriber::with_default(subscriber(lines, filter.into()), || {
            tracing::info!("of the host");
            tracing::debug!("detail of the host");
            tracing::info!(target: "str0m::session", "of str0m");
            tracing::warn!(target: "str0m::session", "warning of str0m");
            tracing::trace!(target: "str0m::session", "packet");
            tracing::trace!(target: "str0m::pacer::leaky", config = "c", "Probe start");
            tracing::trace!(target: "str0m::bwe_::probe::estimator", result = "r", "Probe result");
            tracing::trace!(target: "str0m::bwe_::delay::trendline", "Computed trend None");
        });
        let written = written.0.lock().unwrap().clone();
        String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|l| l.trim().to_string())
            .collect()
    }

    #[test]
    fn the_ordinary_log_gets_no_trace_lines_of_str0m() {
        assert_eq!(
            log_of(DEFAULT_FILTER),
            [
                "INFO ws_host::logging::tests: of the host",
                "WARN str0m::session: warning of str0m"
            ]
        );
    }

    #[test]
    fn a_filter_of_the_users_own_decides_alone_what_is_in_the_log() {
        assert_eq!(log_of("off"), [""; 0]);
        assert_eq!(
            log_of("warn,str0m::pacer=trace"),
            [
                "WARN str0m::session: warning of str0m",
                "TRACE str0m::pacer::leaky: Probe start config=\"c\""
            ]
        );
        assert_eq!(log_of("trace").len(), 8);
    }

    #[test]
    fn the_libraries_that_use_log_say_no_more_than_the_filter_lets_through() {
        for (filter, level) in [
            (DEFAULT_FILTER, log::LevelFilter::Info),
            ("off", log::LevelFilter::Off),
            ("warn,str0m=debug", log::LevelFilter::Debug),
            ("trace", log::LevelFilter::Trace),
        ] {
            let most = EnvFilter::from(filter).max_level_hint();
            assert_eq!(level_for_log(most), level, "{filter}");
        }
    }
}
