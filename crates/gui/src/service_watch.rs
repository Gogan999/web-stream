//! Windows only: keeps up with the web-stream service.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ws_host::serve::Command;
use ws_proto::lock::IgnorePoison;

use crate::host::{Host, Status};

/// How often the service is asked about.
const POLL: Duration = Duration::from_secs(3);
/// How soon it is asked again when `looked` wants another turn.
const SOON: Duration = Duration::from_secs(1);

/// Cheap to clone.
#[derive(Clone)]
pub struct Watcher {
    /// The service: installed (`Some`), and running.
    installed: Arc<Mutex<Option<bool>>>,
    poke: mpsc::Sender<()>,
    /// Open pairing once attached.
    pair: Arc<AtomicBool>,
    pub elevated: bool,
}

impl Watcher {
    /// Asks about the service once before returning. `looked` runs on the watching thread after
    /// each time it asked, with whether the answer changed; it returns true to run again in a
    /// second.
    /// (The window's own upkeep rides along there, so this app has one such timer, not two.)
    pub fn start(
        host: Host,
        pair: bool,
        mut looked: impl FnMut(bool) -> bool + Send + 'static,
    ) -> Self {
        let (poke, pokes) = mpsc::channel();
        let watcher = Self {
            installed: Arc::new(Mutex::new(query())),
            poke,
            pair: Arc::new(AtomicBool::new(pair)),
            elevated: crate::win::is_elevated(),
        };
        let w = watcher.clone();
        let spawned = std::thread::Builder::new()
            .name("ws-service-watch".into())
            .spawn(move || {
                loop {
                    let now = query();
                    let changed = {
                        let mut installed = w.installed.lock().ignore_poison();
                        std::mem::replace(&mut *installed, now) != now
                    };
                    w.act(&host, now);
                    let wait = if looked(changed) { SOON } else { POLL };
                    match pokes.recv_timeout(wait) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("could not watch the service: {e}");
        }
        watcher
    }

    /// Reports `installed` without ever asking the system.
    #[cfg(test)]
    pub fn fake(installed: Option<bool>) -> Self {
        Self {
            installed: Arc::new(Mutex::new(installed)),
            poke: mpsc::channel().0,
            pair: Arc::default(),
            elevated: false,
        }
    }

    /// The service: installed (`Some`), and running.
    pub fn installed(&self) -> Option<bool> {
        *self.installed.lock().ignore_poison()
    }

    /// Asks about the service again now.
    pub fn refresh(&self) {
        let _ = self.poke.send(());
    }

    fn act(&self, host: &Host, installed: Option<bool>) {
        match installed {
            None => {
                if host.attached() {
                    host.log("the service was uninstalled");
                    host.stop();
                }
            }
            Some(running) => {
                if host.is_active() && !host.state().service {
                    host.log(
                        "the Windows service is installed and hosts this PC: stopping this \
                         app's own host, so only one runs",
                    );
                    host.stop();
                } else if running && self.elevated && !host.is_active() {
                    host.attach();
                } else if host.attached()
                    && matches!(host.state().status, Status::Running { .. })
                    && self.pair.swap(false, Ordering::Relaxed)
                {
                    host.command(Command::OpenPairing);
                }
            }
        }
    }
}

fn query() -> Option<bool> {
    ws_host::service::query().unwrap_or_else(|e| {
        tracing::warn!("could not ask about the service: {e:#}");
        None
    })
}
