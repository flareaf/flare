//! The clock a cell reads the time from, which a test can move, and the
//! signal that the server is stopping (docs/threesix-lineage.md "Kept as
//! is"; ARCHITECTURE.md §5).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use time::{Duration, OffsetDateTime};
use tokio::sync::watch;

/// Where the time comes from: the machine, or a moment a test put it at.
/// Clones share one clock.
#[derive(Clone)]
pub struct Clock(Arc<Mutex<Source>>);

enum Source {
    System(Instant),
    Fixed(ClockSample),
}

#[derive(Clone, Copy)]
pub(crate) struct ClockSample {
    pub(crate) wall: OffsetDateTime,
    pub(crate) elapsed: Duration,
}

impl Source {
    fn sample(&self) -> ClockSample {
        match self {
            Self::System(origin) => ClockSample {
                wall: OffsetDateTime::now_utc(),
                elapsed: Duration::try_from(origin.elapsed()).unwrap_or(Duration::MAX),
            },
            Self::Fixed(sample) => *sample,
        }
    }
}

impl Clock {
    /// The machine's clock.
    pub fn system() -> Clock {
        Clock(Arc::new(Mutex::new(Source::System(Instant::now()))))
    }

    /// A clock that stays at `at` until it is set or advanced.
    pub fn fixed(at: OffsetDateTime) -> Clock {
        Clock(Arc::new(Mutex::new(Source::Fixed(ClockSample {
            wall: at,
            elapsed: Duration::ZERO,
        }))))
    }

    pub fn now(&self) -> OffsetDateTime {
        let wall = match &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Source::System(_) => None,
            Source::Fixed(sample) => Some(sample.wall),
        };
        wall.unwrap_or_else(OffsetDateTime::now_utc)
    }

    pub(crate) fn sample(&self) -> ClockSample {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sample()
    }

    /// Unix seconds: the form every table keeps a time in.
    pub fn unix(&self) -> i64 {
        self.now().unix_timestamp()
    }

    pub fn set(&self, at: OffsetDateTime) {
        let mut source = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *source = Source::Fixed(ClockSample {
            wall: at,
            ..source.sample()
        });
    }

    /// Positive intervals advance both clocks; negative intervals correct only wall time.
    pub fn advance(&self, by: Duration) {
        let mut source = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let sample = source.sample();
        *source = Source::Fixed(ClockSample {
            wall: sample.wall + by,
            elapsed: sample.elapsed.saturating_add(by.max(Duration::ZERO)),
        });
    }
}

/// Whether the server has been told to stop. Clones share one signal, and
/// it never goes back. A request that holds itself open (a followed
/// stream, a long-poll) ends when it begins, so a stop is not kept waiting
/// by a request that would never finish by itself.
#[derive(Clone)]
pub struct Closing(watch::Sender<bool>);

impl Closing {
    pub fn new() -> Closing {
        Closing(watch::Sender::new(false))
    }

    /// Says the server is stopping.
    pub fn begin(&self) {
        self.0.send_replace(true);
    }

    pub(crate) fn is_begun(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the server is stopping: at once if it already is.
    pub async fn begun(&self) {
        let mut stopping = self.0.subscribe();
        // An error would mean the sender is gone, and `self` holds it.
        let _ = stopping.wait_for(|stopping| *stopping).await;
    }
}

impl Default for Closing {
    fn default() -> Closing {
        Closing::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_progression_keeps_wall_corrections_out_of_elapsed() {
        let clock = Clock::fixed(OffsetDateTime::UNIX_EPOCH);
        let shared = clock.clone();
        assert_eq!(shared.sample().elapsed, Duration::ZERO);
        clock.advance(Duration::seconds(30));
        assert_eq!(shared.unix(), 30);
        assert_eq!(shared.sample().elapsed, Duration::seconds(30));
        clock.set(OffsetDateTime::UNIX_EPOCH + Duration::days(1));
        clock.advance(-Duration::seconds(1));
        assert_eq!(shared.unix(), 86_399);
        assert_eq!(shared.sample().elapsed, Duration::seconds(30));
    }

    #[test]
    fn system_clock_moves() {
        let apart = OffsetDateTime::now_utc() - Clock::system().now();
        assert!(apart.abs() < Duration::seconds(5));
    }
}
