//! What [`IgnorePoison`] logs. A test program of its own, since it logs once in a process.

use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::span;
use ws_proto::lock::IgnorePoison;

/// Keeps the `place` of each event logged.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Visit for Log {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "place" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

#[test]
fn only_the_first_poison_ignored_is_logged_with_the_place_that_took_the_lock() {
    let lock = Arc::new(Mutex::new(0));
    let held = lock.clone();
    let holder = std::thread::spawn(move || {
        let _guard = held.lock().unwrap();
        panic!("while holding the lock");
    });
    assert!(holder.join().is_err());

    let log = Log::default();
    tracing::subscriber::with_default(log.clone(), || {
        *Mutex::new(0).lock().ignore_poison() += 1;
        assert!(log.0.lock().unwrap().is_empty(), "nothing was poisoned");
        for _ in 0..100 {
            *lock.lock().ignore_poison() += 1;
        }
    });
    assert_eq!(*lock.lock().ignore_poison(), 100);
    let places = log.0.lock().unwrap();
    assert_eq!(places.len(), 1, "{places:?}");
    assert!(places[0].contains("lock_log.rs"), "{places:?}");
}
