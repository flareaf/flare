//! Closed delivery counts (docs/guidelines/delivery.md D2–D5): only the two
//! counts approved for local collection, with one UTC day as their unit.

mod directory;
#[cfg(test)]
mod tests;
mod worker;

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;

use serde::Serialize;
use time::{Date, Duration as Elapsed, OffsetDateTime, UtcOffset};

use crate::state::{Clock, ClockSample};

const MAX_COUNT: u64 = 1_000_000_000;
const KEEP: Elapsed = Elapsed::days(31);
const KEEP_MARKERS: Elapsed = Elapsed::days(367);
const SETTLE: Elapsed = Elapsed::minutes(10);
const MAX_CLOCK_ERROR: Elapsed = Elapsed::seconds(2);

type Withheld = BTreeSet<(Date, Date)>;

#[derive(Clone, Copy, Default, Serialize)]
struct Counts {
    queued: u64,
    expired: u64,
}

struct Day {
    counts: Counts,
    complete: bool,
}

impl Day {
    fn new(complete: bool) -> Self {
        Self {
            counts: Counts::default(),
            complete,
        }
    }
}

#[derive(Clone, Copy)]
struct Snapshot {
    date: Date,
    counts: Counts,
    settled_at: Elapsed,
}

#[derive(Clone, Copy)]
pub(crate) enum DeliveryCount {
    Queued,
    Expired,
}

struct Timeline {
    last: ClockSample,
    baseline: ClockSample,
    retention_base: ClockSample,
    retention_restored: bool,
    uncovered_since: Date,
    available: bool,
    stopped: Option<Elapsed>,
    open: Day,
    closed: VecDeque<Snapshot>,
    committing: Option<Date>,
    waiting: bool,
    withheld: Withheld,
}

impl Timeline {
    fn new(at: ClockSample) -> Self {
        Self {
            last: at,
            baseline: at,
            retention_base: at,
            retention_restored: false,
            uncovered_since: at.wall.date(),
            available: false,
            stopped: None,
            open: Day::new(false),
            closed: VecDeque::new(),
            committing: None,
            waiting: false,
            withheld: BTreeSet::new(),
        }
    }

    fn observe(&mut self, at: ClockSample) -> bool {
        let last = std::mem::replace(&mut self.last, at);
        let today = at.wall.date();
        let previous = last.wall.date();
        if !self.available {
            self.uncovered_since = self.uncovered_since.min(today);
        }
        let expected = self
            .baseline
            .wall
            .saturating_add(at.elapsed - self.baseline.elapsed);
        let step = at.wall < last.wall
            || (at.wall - expected).abs() > MAX_CLOCK_ERROR
            || (today != previous && today != expected.date());
        let skipped = (today - previous).whole_days() > 1;
        if step || skipped {
            self.withhold(
                previous.min(today).min(expected.date()),
                previous.max(today).max(expected.date()),
            );
            // Even a step outside a candidate's date breaks its settling interval.
            for day in &mut self.closed {
                if day.settled_at > last.elapsed {
                    day.settled_at = at.elapsed + SETTLE;
                }
            }
            self.baseline = at;
            return true;
        }
        if today == previous || self.stopped.is_some() {
            return false;
        }
        let next = Day::new(self.available);
        let old = std::mem::replace(&mut self.open, next);
        if old.complete {
            let boundary = today.midnight().assume_utc();
            let crossed =
                (last.elapsed + (boundary - last.wall)).max(at.elapsed - (at.wall - boundary));
            self.closed.push_back(Snapshot {
                date: previous,
                counts: old.counts,
                settled_at: crossed + SETTLE,
            });
        }
        self.closed
            .retain(|day| day.date >= today.saturating_sub(KEEP));
        false
    }

    fn withhold(&mut self, from: Date, through: Date) {
        if (from..=through).contains(&self.last.wall.date()) {
            self.open.complete = false;
        }
        self.closed
            .retain(|day| !(from..=through).contains(&day.date));
        if self.withheld.len() >= KEEP_MARKERS.whole_days() as usize {
            // A prolonged storage outage need not keep each disjoint correction in memory.
            let low = self
                .withheld
                .iter()
                .map(|&(day, _)| day)
                .min()
                .unwrap_or(from);
            let high = self
                .withheld
                .iter()
                .map(|&(_, day)| day)
                .max()
                .unwrap_or(through);
            self.withheld.clear();
            self.withheld.insert((from.min(low), through.max(high)));
        } else {
            self.withheld.insert((from, through));
        }
    }

    fn ready(&mut self) -> Option<Snapshot> {
        let day = *self.closed.front()?;
        if !self.available
            || !self.withheld.is_empty()
            || self.stopped.unwrap_or(self.last.elapsed) < day.settled_at
        {
            return None;
        }
        if self.committing.is_some_and(|before| before <= day.date) {
            self.waiting = true;
            return None;
        }
        Some(day)
    }
}

pub(crate) struct DeliveryMetrics {
    clock: Clock,
    timeline: Mutex<Option<Timeline>>,
    worker: OnceLock<thread::Thread>,
}

impl DeliveryMetrics {
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            clock,
            timeline: Mutex::new(None),
            worker: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Timeline>> {
        self.timeline.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sample(&self) -> ClockSample {
        let at = self.clock.sample();
        ClockSample {
            wall: at.wall.to_offset(UtcOffset::UTC),
            ..at
        }
    }

    fn wake(&self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn observe(&self, timeline: &mut Timeline) {
        if timeline.observe(self.sample()) {
            self.wake();
        }
    }

    fn tick(&self) {
        if let Some(timeline) = self.lock().as_mut() {
            self.observe(timeline);
        }
    }

    fn begin(&self) -> bool {
        let mut timeline = self.lock();
        if timeline.is_some() {
            return false;
        }
        *timeline = Some(Timeline::new(self.sample()));
        true
    }

    pub(crate) fn finish(&self) {
        let mut guard = self.lock();
        if let Some(timeline) = guard.as_mut().filter(|t| t.stopped.is_none()) {
            self.observe(timeline);
            timeline.stopped = Some(timeline.last.elapsed);
        }
    }

    /// Called with the SQLite writer lock just before COMMIT. Reserve the
    /// relevant day without holding a collector lock across database I/O.
    pub(crate) fn reserve(&self, count: DeliveryCount, amount: u64) -> Option<Commit<'_>> {
        if amount == 0 {
            return None;
        }
        let mut guard = self.lock();
        let timeline = guard.as_mut().filter(|t| t.stopped.is_none())?;
        self.observe(timeline);
        let before = timeline.last.wall.date();
        timeline.committing = Some(before);
        Some(Commit {
            metrics: self,
            before,
            count,
            amount,
            resolved: false,
        })
    }

    fn checkpoint(
        &self,
        durable: Option<Date>,
        retained_at: Option<OffsetDateTime>,
    ) -> Option<(OffsetDateTime, Date, Withheld)> {
        let mut guard = self.lock();
        let timeline = guard.as_mut()?;
        self.observe(timeline);
        if !timeline.retention_restored {
            if let Some(retained) = retained_at {
                timeline.retention_base.wall = retained;
            }
            timeline.retention_restored = true;
        }
        if !timeline.available {
            if let Some(high) = durable.filter(|day| timeline.uncovered_since <= *day) {
                timeline.withhold(timeline.uncovered_since, high);
            }
            timeline.available = true;
        }
        // Age evidence by elapsed progress, not by wall steps or midnight samples.
        let elapsed = timeline.stopped.unwrap_or(timeline.last.elapsed);
        let age = timeline
            .retention_base
            .wall
            .saturating_add(elapsed - timeline.retention_base.elapsed);
        Some((age, timeline.last.wall.date(), timeline.withheld.clone()))
    }

    fn reconciled(&self, ranges: &Withheld) {
        if let Some(timeline) = self.lock().as_mut() {
            timeline.withheld.retain(|range| !ranges.contains(range));
        }
    }

    fn unavailable(&self) {
        if let Some(timeline) = self.lock().as_mut() {
            if timeline.available {
                timeline.uncovered_since = timeline.last.wall.date();
            }
            timeline.available = false;
            timeline.open.complete = false;
            timeline.closed.clear();
        }
    }

    fn withhold(&self, day: Date) {
        if let Some(timeline) = self.lock().as_mut() {
            timeline.withhold(day, day);
        }
    }

    fn ready(&self) -> Option<Snapshot> {
        let mut guard = self.lock();
        let timeline = guard.as_mut()?;
        self.observe(timeline);
        timeline.ready()
    }

    /// Recheck coverage after staging and recording the UTC day on disk.
    fn claim(&self, date: Date) -> bool {
        let mut guard = self.lock();
        let Some(timeline) = guard.as_mut() else {
            return false;
        };
        self.observe(timeline);
        if timeline.ready().is_some_and(|day| day.date == date) {
            timeline.closed.pop_front();
            true
        } else {
            false
        }
    }
}

/// An early error or a rollback releases the reservation without counting.
pub(crate) struct Commit<'a> {
    metrics: &'a DeliveryMetrics,
    before: Date,
    count: DeliveryCount,
    amount: u64,
    resolved: bool,
}

impl Commit<'_> {
    pub(crate) fn committed(mut self) {
        self.release(true);
        self.resolved = true;
    }

    fn release(&self, committed: bool) {
        let mut guard = self.metrics.lock();
        let Some(timeline) = guard.as_mut() else {
            return;
        };
        timeline.committing = None;
        if committed {
            self.metrics.observe(timeline);
            let after = timeline.last.wall.date();
            if after != self.before {
                // A successful commit straddled midnight. Neither count is known.
                timeline.withhold(after.min(self.before), after.max(self.before));
                self.metrics.wake();
            } else if timeline.open.complete {
                let count = match self.count {
                    DeliveryCount::Queued => &mut timeline.open.counts.queued,
                    DeliveryCount::Expired => &mut timeline.open.counts.expired,
                };
                if self.amount <= MAX_COUNT - *count {
                    *count += self.amount;
                } else {
                    timeline.withhold(after, after);
                    self.metrics.wake();
                }
            }
        }
        let waiting = std::mem::take(&mut timeline.waiting);
        drop(guard);
        if waiting {
            self.metrics.wake();
        }
    }
}

impl Drop for Commit<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.release(false);
        }
    }
}
