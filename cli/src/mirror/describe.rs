//! The mirror asks its cell for its description off the status loop, so a
//! slow `/v1/cell` never holds a status write or a device event and a
//! healthy mirror never reads `stale` (docs/guidelines/mirror.md M5). Core
//! answers a changed description with `ServerInfoChanged`; the loop also
//! sees each request end, and while media is still not set it asks again,
//! at once for a request that came meanwhile, else after a backoff that
//! doubles up to a cap. A cell that offers no media is asked again at the
//! cap, so one that starts offering it is found.

use std::time::Duration;

use flare_core::Core;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// What woke the loop: a request ended, or the next one is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Ended,
    Due,
}

/// At most one description request in flight; dropped with the run.
pub struct Describe {
    running: Option<JoinHandle<()>>,
    /// A request that came while one ran; it runs when that one ends.
    again: bool,
    due: Option<Instant>,
    delay: Duration,
    first: Duration,
    cap: Duration,
}

impl Default for Describe {
    fn default() -> Self {
        Self::new(Duration::from_secs(2), Duration::from_secs(300))
    }
}

impl Describe {
    fn new(first: Duration, cap: Duration) -> Self {
        Self {
            running: None,
            again: false,
            due: None,
            delay: first,
            first,
            cap,
        }
    }

    /// Asks the cell for its description, or, while a request runs, keeps
    /// the ask for when it ends.
    pub fn ask(&mut self, core: &Core) {
        self.ask_with(work(core));
    }

    /// Settles a step once the loop has tried to set media (`known`).
    pub fn settle(&mut self, core: &Core, step: Step, known: bool) {
        self.settle_with(step, known, work(core));
    }

    /// Resolves when the running request ends or the next one is due;
    /// never, when neither waits. Safe to drop at any await.
    pub async fn next(&mut self) -> Step {
        if let Some(running) = self.running.as_mut() {
            // A request that failed or was aborted ended all the same.
            let _ended = running.await;
            self.running = None;
            return Step::Ended;
        }
        match self.due {
            Some(due) => {
                tokio::time::sleep_until(due).await;
                self.due = None;
                Step::Due
            }
            None => std::future::pending().await,
        }
    }

    fn ask_with(&mut self, work: impl Future<Output = ()> + Send + 'static) {
        if self.running.is_some() {
            self.again = true;
            return;
        }
        self.again = false;
        self.due = None;
        self.running = Some(tokio::spawn(work));
    }

    fn settle_with(
        &mut self,
        step: Step,
        known: bool,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        if known {
            self.again = false;
            self.due = None;
            self.delay = self.first;
            return;
        }
        match step {
            Step::Due => self.ask_with(work),
            Step::Ended if self.again => {
                self.delay = self.first;
                self.ask_with(work);
            }
            Step::Ended => {
                self.due = Some(Instant::now() + self.delay);
                self.delay = (self.delay * 2).min(self.cap);
            }
        }
    }
}

/// One request; nothing runs until it is spawned.
fn work(core: &Core) -> impl Future<Output = ()> + Send + 'static {
    let core = core.clone();
    async move {
        core.server_info().await;
    }
}

impl Drop for Describe {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
        }
    }
}

#[cfg(test)]
#[path = "describe_tests.rs"]
mod tests;
