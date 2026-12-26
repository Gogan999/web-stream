//! [`ws_host::logging::init`] as the programs call it. It sets up the whole process and can do so only
//! once, so this file has one test and must not get a second.

use tracing::level_filters::LevelFilter;

/// The listener for str0m's probes wants trace lines, and tracing passes the most that anyone wants
/// on to the `log` crate. SCTP and DTLS, which use that, would then make a record for each packet.
#[test]
fn the_libraries_that_use_log_are_not_asked_for_trace_lines() {
    // SAFETY: this is the only test of the process, and nothing else in it uses the environment now:
    // the test harness only waits for this thread.
    unsafe { std::env::remove_var("RUST_LOG") };
    ws_host::logging::init(tracing_subscriber::fmt::layer().with_writer(std::io::sink));
    assert_eq!(LevelFilter::current(), LevelFilter::TRACE, "no listener");
    assert_eq!(log::max_level(), log::LevelFilter::Info);
}
