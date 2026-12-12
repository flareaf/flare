//! The log lines a test reads, to check what a line holds (docs/guidelines/observability.md O1, O3, O6).

use std::io::Write;
use std::sync::{Arc, Mutex};

use flare_server::obs;
use tracing::Dispatch;
use tracing::subscriber::{DefaultGuard, NoSubscriber};

/// What a subscriber wrote, shared with the test.
#[derive(Clone, Default)]
pub struct Lines(Arc<Mutex<Vec<u8>>>);

impl Lines {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// This thread's capturing subscriber, and a second dispatcher beside it.
pub struct Capture {
    _default: DefaultGuard,
    _second: Dispatch,
}

/// The lines this thread logs while the `Capture` lives.
///
/// `tracing` decides once per call site whether any subscriber wants it.
/// While only one dispatcher exists, it asks the default of whichever
/// thread reaches the site first, so a site another test of the same
/// binary reached first stayed off for this one. With a second dispatcher
/// it asks every dispatcher, this test's among them.
pub fn capture() -> (Lines, Capture) {
    let second = Dispatch::new(NoSubscriber::new());
    let lines = Lines::default();
    let writer = lines.clone();
    let default = tracing::subscriber::set_default(obs::subscriber(move || writer.clone()));
    let capture = Capture {
        _default: default,
        _second: second,
    };
    (lines, capture)
}
