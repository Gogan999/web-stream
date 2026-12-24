//! What the host costs a PC nobody is streaming from: worker threads and wakeups.
//!
//! **Worker threads (GOAL-50 E2).** tokio starts one worker per core, so on a 24-core PC the
//! service's two processes had 48 of them for a load that never fills one core. [`multi_thread`]
//! starts [`WORKERS`] instead (fewer on a PC with fewer cores). What the number has to cover is
//! tasks that hold a worker at the same time:
//!
//! - The media loop and the uploads block for up to seconds (opening a capture, joining its
//!   threads, writing a file), but under `block_in_place`, which gives the worker's place to
//!   another thread first. However many of those run at once, no worker is lost to them.
//! - `spawn_blocking` (file reads, compressing the web client) has threads of its own.
//! - What does hold a worker is short: writing the paired browsers' file (one at a time, under a
//!   lock) and the TLS handshakes of new connections.
//! - While streaming, up to three tasks have something to do at one moment: video for each of two
//!   streams or the link's reader, the link's writer, and the media loop.
//!
//! So three can be busy and one is spare. The transport, capture, encoding, audio and input are not
//! in the count: they have threads of their own.
//!
//! **Wakeups (E12).** With no browser connected the network process looked at the connection state
//! five times a second, and the service at its host twice a second. Both now wait to be told (see
//! `split` and `service::scm`).
//!
//! **Measurement switches (G-D14)**, each read once per process: `WS_G50_WORKERS=old` restores one
//! worker per core, `WS_G50_WAKEUPS=old` the two polls.

use std::sync::OnceLock;

/// Worker threads of a runtime, at most.
const WORKERS: usize = 4;

/// A multi-threaded runtime with everything enabled and [`WORKERS`] workers.
pub fn multi_thread() -> tokio::runtime::Builder {
    static COUNT: OnceLock<Option<usize>> = OnceLock::new();
    let count = *COUNT.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(WORKERS, |n| n.get());
        let old = is_old(std::env::var("WS_G50_WORKERS").ok().as_deref());
        ws_diag::diag!("g50_switch", "name=WS_G50_WORKERS old={old}");
        workers(old, cores)
    });
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(count) = count {
        builder.worker_threads(count);
    }
    builder
}

/// How many workers to ask for; `None` leaves it to tokio.
fn workers(old: bool, cores: usize) -> Option<usize> {
    (!old).then(|| cores.min(WORKERS))
}

/// Whether `WS_G50_WAKEUPS=old` asked for the idle polls from before GOAL-50. The caller logs it:
/// the network process to the diagnostic log, the service to its own. A diagnostic log of the
/// service's would hold that one line, and a session host started in the same second would overwrite
/// it.
pub(crate) fn wakeups_old() -> bool {
    static OLD: OnceLock<bool> = OnceLock::new();
    *OLD.get_or_init(|| is_old(std::env::var("WS_G50_WAKEUPS").ok().as_deref()))
}

/// What a switch's value means; anything but `old` is the default.
fn is_old(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("old"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_pc_gets_few_workers_and_a_small_one_no_more_than_its_cores() {
        assert_eq!(workers(false, 24), Some(WORKERS));
        assert_eq!(workers(false, 2), Some(2));
        assert_eq!(workers(false, 1), Some(1));
        assert_eq!(workers(true, 24), None);
    }

    #[test]
    fn only_old_restores_the_old_behaviour() {
        assert!(!is_old(None));
        assert!(!is_old(Some("")));
        assert!(!is_old(Some("new")));
        assert!(is_old(Some("old")));
        assert!(is_old(Some(" Old")));
    }

    /// The media loop blocks under `block_in_place`; more such tasks than there are workers must
    /// leave the others running.
    #[test]
    fn blocked_tasks_do_not_take_the_workers() {
        use std::sync::mpsc;
        use std::time::Duration;

        let runtime = multi_thread().build().unwrap();
        let (started, starts) = mpsc::channel();
        let mut holds = Vec::new();
        for _ in 0..WORKERS * 2 {
            let (hold, held) = mpsc::channel::<()>();
            holds.push(hold);
            let started = started.clone();
            runtime.spawn(async move {
                tokio::task::block_in_place(|| {
                    started.send(()).unwrap();
                    let _ = held.recv();
                });
            });
        }
        for _ in 0..WORKERS * 2 {
            starts.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        let (done, ran) = mpsc::channel();
        runtime.spawn(async move { done.send(()).unwrap() });
        ran.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(holds);
    }
}
