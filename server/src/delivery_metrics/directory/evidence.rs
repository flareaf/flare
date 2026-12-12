//! Private daily coverage evidence (docs/guidelines/delivery.md D2–D4).

use std::collections::{BTreeMap, btree_map::Entry};
use std::io;

use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime, format_description::well_known::Iso8601};

use crate::delivery_metrics::{Counts, KEEP_MARKERS, Withheld};

/// A pending correction can be completed after a crash; a missing written
/// marker needs operator evidence. Day numbers do not depend on count files.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct State {
    pub(super) source_tier: String,
    pub(super) source_cell: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) high_water_day: Option<i32>,
    pub(super) retention_nanos: i128,
    pub(super) unclean: bool,
    // UTC label -> elapsed-backed retention day at claim time.
    pub(super) claims: BTreeMap<i32, i32>,
    pub(super) markers: BTreeMap<i32, Marker>,
}

impl State {
    pub(super) fn refresh(
        &mut self,
        retained: OffsetDateTime,
        today: Date,
        withheld: &Withheld,
        recover: bool,
    ) -> bool {
        let age = retained.date().to_julian_day();
        let oldest = retained.date().saturating_sub(KEEP_MARKERS).to_julian_day();
        let observed = today.to_julian_day().min(age);
        let previous = self.markers.len();
        self.markers.retain(|&day, _| {
            (oldest..=age).contains(&day)
                || self
                    .claims
                    .get(&day)
                    .is_some_and(|claimed| *claimed >= oldest)
        });
        let mut dirty = self.markers.len() != previous
            || self.retention_nanos != retained.unix_timestamp_nanos();
        self.retention_nanos = retained.unix_timestamp_nanos();
        for &(first, last) in withheld {
            let first = first.to_julian_day();
            let last = last.to_julian_day();
            // A rollback can correct later claims, not disqualify future unclaimed days.
            let days = (first.max(oldest)..=last.min(observed)).chain(
                self.claims
                    .range(first..=last)
                    .filter_map(|(&day, &claimed)| (claimed >= oldest).then_some(day)),
            );
            for day in days {
                if let Entry::Vacant(entry) = self.markers.entry(day) {
                    entry.insert(Marker::Pending);
                    dirty = true;
                }
            }
        }
        if recover {
            for (&day, &claimed) in &self.claims {
                if claimed >= oldest
                    && let Entry::Vacant(entry) = self.markers.entry(day)
                {
                    entry.insert(Marker::Pending);
                    dirty = true;
                }
            }
        }
        dirty
    }

    pub(super) fn prune_claims(&mut self, age: Date) -> bool {
        let oldest = age.saturating_sub(KEEP_MARKERS).to_julian_day();
        let before = self.claims.len();
        self.claims.retain(|_, claimed_on| *claimed_on >= oldest);
        self.claims.len() != before
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Marker {
    Pending,
    Written,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Source<'a> {
    pub(super) source_tier: &'a str,
    pub(super) source_cell: &'a str,
    pub(super) window_start: String,
}

#[derive(Serialize)]
pub(super) struct Body<'a> {
    pub(super) metric: &'static str,
    #[serde(flatten)]
    pub(super) source: Source<'a>,
    pub(super) counts: &'a Counts,
}

pub(super) fn date(day: i32) -> io::Result<Date> {
    Date::from_julian_day(day)
        .ok()
        .filter(|day| (0..=9999).contains(&day.year()))
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

pub(super) fn marker_name(day: Date) -> String {
    format!("delivery-{day}.withheld.json")
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Count,
    Marker,
    Temp,
}

pub(super) fn snapshot_name(name: &str) -> Option<(Date, Kind)> {
    let (date, kind) = if let Some(file) = name.strip_prefix("delivery-") {
        if let Some(date) = file.strip_suffix(".withheld.json") {
            (date, Kind::Marker)
        } else {
            (file.strip_suffix(".json")?, Kind::Count)
        }
    } else {
        (
            name.strip_prefix(".flare-delivery-")?
                .strip_suffix(".tmp")?,
            Kind::Temp,
        )
    };
    let parsed = Date::parse(date, &Iso8601::DATE).ok()?;
    (date.len() == 10 && parsed.to_string() == date).then_some((parsed, kind))
}
