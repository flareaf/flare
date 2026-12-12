//! Local snapshots (docs/guidelines/delivery.md D4): one private directory
//! per cell, and a completed counter body is published once or not at all.

mod evidence;

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, Metadata, symlink_metadata};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Serialize;
use time::{Date, OffsetDateTime};

use self::evidence::{Body, Kind, Marker, Source, State, date, marker_name, snapshot_name};
use super::{DeliveryMetrics, KEEP, KEEP_MARKERS};
use crate::config::MetricsTier;

pub(super) const STATE: &str = ".flare-delivery-state.json";
const STAGE: &str = ".flare-delivery-stage.tmp";
const MAX_STATE: u64 = 128 * 1024;

pub(super) struct Directory<'a> {
    lease: File,
    path: &'a Path,
    tier: &'static str,
    cell: &'a str,
    high: Option<Date>,
    initialized: bool,
    armed: bool,
    cleaned_on: Option<Date>,
}

impl<'a> Directory<'a> {
    pub(super) fn open(path: &'a Path, tier: MetricsTier, cell: &'a str) -> io::Result<Self> {
        match DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let lease = File::from(fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        private(&lease.metadata()?)?;
        // Keep this lease even after failure; never adopt a replacement volume.
        lease.try_lock().map_err(io::Error::from)?;
        Ok(Self {
            lease,
            path,
            tier: match tier {
                MetricsTier::Local => "local",
                MetricsTier::Staging => "staging",
                MetricsTier::Production => "production",
            },
            cell,
            high: None,
            initialized: false,
            armed: false,
            cleaned_on: None,
        })
    }

    pub(super) fn flush(
        &mut self,
        metrics: &DeliveryMetrics,
        cancelled: &AtomicBool,
    ) -> io::Result<()> {
        self.flush_claiming(metrics, cancelled, |day| metrics.claim(day))
    }

    fn flush_claiming(
        &mut self,
        metrics: &DeliveryMetrics,
        cancelled: &AtomicBool,
        claim: impl Fn(Date) -> bool,
    ) -> io::Result<()> {
        self.check(cancelled)?;
        let saved = self.load()?;
        let retained = saved
            .as_ref()
            .map(|state| OffsetDateTime::from_unix_timestamp_nanos(state.retention_nanos))
            .transpose()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let Some((retained, today, withheld)) = metrics.checkpoint(self.high, retained) else {
            return Ok(());
        };
        let mut state = saved.unwrap_or_else(|| State {
            source_tier: self.tier.to_owned(),
            source_cell: self.cell.to_owned(),
            high_water_day: None,
            retention_nanos: retained.unix_timestamp_nanos(),
            unclean: false,
            claims: BTreeMap::new(),
            markers: BTreeMap::new(),
        });
        let recovering = !self.armed && state.unclean;
        let dirty = state.refresh(retained, today, &withheld, recovering) | !state.unclean;
        state.unclean = true;
        self.reconcile(&mut state, dirty, cancelled)?;
        self.armed = true;
        metrics.reconciled(&withheld);
        let age = retained.date();
        if self.cleaned_on != Some(age) {
            self.clean(&state, age, cancelled)?;
            if state.prune_claims(age) {
                self.save(&state, cancelled)?;
            }
            self.cleaned_on = Some(age);
        }
        while let Some(snapshot) = metrics.ready() {
            self.check(cancelled)?;
            let day = snapshot.date;
            let label = day.to_julian_day();
            if state.claims.contains_key(&label)
                || state.markers.contains_key(&label)
                || self.marker_exists(day)?
            {
                if !metrics.claim(day) {
                    break;
                }
                continue;
            }
            date(label)?;
            state.claims.insert(label, age.to_julian_day());
            state.high_water_day = state.high_water_day.max(Some(label));
            self.save(&state, cancelled)?;
            self.high = self.high.max(Some(day));
            let body = Body {
                metric: "flare_delivery_window_v1",
                source: self.source(day),
                counts: &snapshot.counts,
            };
            let file = format!("delivery-{day}.json");
            match self.publish(&file, &body, cancelled, || claim(day)) {
                Ok(true) => {}
                Ok(false) => {
                    // No link was attempted. Keep the high-water mark, but allow a retry.
                    state.claims.remove(&label);
                    self.save(&state, cancelled)?;
                    break;
                }
                Err(error) => {
                    if !cancelled.load(Ordering::Acquire) {
                        metrics.withhold(day);
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Called only after the stopped timeline and its markers have drained.
    pub(super) fn finish(&mut self, cancelled: &AtomicBool) -> io::Result<()> {
        self.check(cancelled)?;
        let mut state = self.load()?.ok_or(io::ErrorKind::InvalidData)?;
        state.unclean = false;
        self.save(&state, cancelled)
    }

    fn reconcile(
        &mut self,
        state: &mut State,
        dirty: bool,
        cancelled: &AtomicBool,
    ) -> io::Result<()> {
        if dirty {
            self.save(state, cancelled)?;
        }
        let mut pending = false;
        for (&day, marker) in &mut state.markers {
            self.check(cancelled)?;
            let day = date(day)?;
            let found = self.check_marker(day);
            if *marker == Marker::Pending {
                pending = true;
                // A previous attempt may have linked the marker before losing power.
                if let Err(error) = found {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(error);
                    }
                    self.publish(&marker_name(day), &self.source(day), cancelled, || true)?;
                }
                *marker = Marker::Written;
            } else {
                found?;
            }
        }
        if pending {
            self.save(state, cancelled)?;
        }
        Ok(())
    }

    fn load(&mut self) -> io::Result<Option<State>> {
        match self.read(STATE, MAX_STATE) {
            Ok(bytes) => {
                let state: State = serde_json::from_slice(&bytes)?;
                let high = state.high_water_day.map(date).transpose()?;
                if state.source_tier != self.tier
                    || state.source_cell != self.cell
                    || high < self.high
                    || state.claims.last_key_value().map(|(&day, _)| day) > state.high_water_day
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                // A preceding rename might have reached the directory before its fsync failed.
                self.lease.sync_all()?;
                self.initialized = true;
                self.high = high;
                Ok(Some(state))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !self.initialized => {
                for entry in Dir::read_from(&self.lease)? {
                    if entry?
                        .file_name()
                        .to_str()
                        .ok()
                        .and_then(snapshot_name)
                        .is_some_and(|(_, kind)| kind != Kind::Temp)
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn save(&mut self, state: &State, cancelled: &AtomicBool) -> io::Result<()> {
        self.stage(state, cancelled)?;
        self.check(cancelled)?;
        fs::renameat(&self.lease, STAGE, &self.lease, STATE)?;
        self.initialized = true;
        self.lease.sync_all()
    }

    fn publish(
        &self,
        name: &str,
        body: &impl Serialize,
        cancelled: &AtomicBool,
        claim: impl FnOnce() -> bool,
    ) -> io::Result<bool> {
        self.stage(body, cancelled)?;
        self.check(cancelled)?;
        let claimed = claim() && !cancelled.load(Ordering::Acquire);
        if claimed {
            // No replacement of a count body or a marker already visible to a reader.
            fs::linkat(&self.lease, STAGE, &self.lease, name, AtFlags::empty())?;
        }
        fs::unlinkat(&self.lease, STAGE, AtFlags::empty())?;
        self.lease.sync_all()?;
        Ok(claimed)
    }

    fn stage(&self, body: &impl Serialize, cancelled: &AtomicBool) -> io::Result<()> {
        self.check(cancelled)?;
        self.unlink_regular(STAGE)?;
        let mut file = File::from(fs::openat(
            &self.lease,
            STAGE,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        serde_json::to_writer(&mut file, body)?;
        if file.metadata()?.len() > MAX_STATE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        file.sync_all()
    }

    fn clean(&self, state: &State, age: Date, cancelled: &AtomicBool) -> io::Result<()> {
        self.check(cancelled)?;
        let mut changed = false;
        for entry in Dir::read_from(&self.lease)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Some((day, kind)) = snapshot_name(name) else {
                continue;
            };
            let label = day.to_julian_day();
            let expired = match kind {
                Kind::Count => {
                    let day = state.claims.get(&label).copied().unwrap_or(label);
                    day < age.saturating_sub(KEEP).to_julian_day()
                }
                Kind::Marker => {
                    let oldest = age.saturating_sub(KEEP_MARKERS);
                    !state.markers.contains_key(&label)
                        && (day < oldest
                            || state
                                .claims
                                .get(&label)
                                .is_some_and(|claimed| *claimed < oldest.to_julian_day()))
                }
                Kind::Temp => true,
            };
            if expired {
                self.check(cancelled)?;
                changed |= self.unlink_regular(name)?;
            }
        }
        if changed {
            self.lease.sync_all()?;
        }
        Ok(())
    }

    fn unlink_regular(&self, name: &str) -> io::Result<bool> {
        match fs::statat(&self.lease, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {
                fs::unlinkat(&self.lease, name, AtFlags::empty())?;
                Ok(true)
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn check(&self, cancelled: &AtomicBool) -> io::Result<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let pinned = self.lease.metadata()?;
        let named = symlink_metadata(self.path)?;
        if !named.is_dir() || (pinned.dev(), pinned.ino()) != (named.dev(), named.ino()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        private(&named)
    }

    fn read(&self, name: &str, limit: u64) -> io::Result<Vec<u8>> {
        let file = File::from(fs::openat(
            &self.lease,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let info = file.metadata()?;
        private(&info)?;
        if !info.is_file() || info.len() > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    fn marker_exists(&self, day: Date) -> io::Result<bool> {
        match fs::statat(&self.lease, marker_name(day), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn check_marker(&self, day: Date) -> io::Result<()> {
        let expected = serde_json::to_vec(&self.source(day))?;
        let bytes = self.read(&marker_name(day), expected.len() as u64)?;
        if bytes != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn source(&self, day: Date) -> Source<'_> {
        Source {
            source_tier: self.tier,
            source_cell: self.cell,
            window_start: format!("{day}T00:00:00Z"),
        }
    }
}

fn private(metadata: &Metadata) -> io::Result<()> {
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
