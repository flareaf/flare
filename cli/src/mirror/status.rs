//! The mirror's status file, `<dir>/mirror.status.json`: state, counts and
//! unix times only, never a name, a text or an id (docs/guidelines/mirror.md
//! M3). It is written owner-only and atomically (M4), and a gap is measured
//! from `last_contact_at`, or before any contact from `since`, never from
//! `updated_at` (M5), so `flare mirror status` reads it without opening the
//! device or its lock. The mark beside it, written when `flare link
//! --mirror` links the directory, says the directory is a mirror's: only
//! there does `mirror run` start, and every command that would send or
//! mark read refuses it (M2).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::out::Out;

/// The file's name inside the account's directory.
const FILE: &str = "mirror.status.json";
/// An empty owner-only file `flare link --mirror` leaves in its directory.
const MARK: &str = "mirror.role";
/// A cell keeps a mailbox item this long (docs/guidelines/delivery.md D3).
pub const MAILBOX_SECONDS: u64 = 30 * DAY;
pub const DAY: u64 = 24 * 60 * 60;

/// What `flare mirror run` last wrote. Every key is always present; a time
/// not yet known is `null`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub version: u32,
    pub state: MirrorState,
    /// This run started at this time.
    pub started_at: u64,
    /// The first run in this directory started at this time; kept across
    /// restarts, it measures a gap until the mirror first reaches its cell.
    pub since: u64,
    /// The process was alive at this time.
    pub updated_at: u64,
    /// The mirror last reached its cell at this time.
    pub last_contact_at: Option<u64>,
    pub last_event_at: Option<u64>,
    pub connected: bool,
    pub devices: u32,
    pub chats: u32,
    pub last_message_at: Option<u64>,
}

/// What the mirror is doing; nothing else is accepted from the file (M3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorState {
    /// Not in contact with the cell: starting, connecting or offline.
    Offline,
    Online,
    /// Its last write was a clean stop.
    Stopping,
    /// Its device was removed (M6).
    Removed,
}

impl MirrorState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Online => "online",
            Self::Stopping => "stopping",
            Self::Removed => "removed",
        }
    }
}

impl Status {
    /// A run starting at `now`, keeping the first-seen time and the last
    /// contact of the run before it.
    pub fn new(now: u64, previous: Option<&Status>) -> Self {
        Self {
            version: 1,
            state: MirrorState::Offline,
            started_at: now,
            since: previous.map_or(now, |previous| previous.since.min(now)),
            updated_at: now,
            last_contact_at: previous.and_then(|previous| previous.last_contact_at),
            last_event_at: None,
            connected: false,
            devices: 0,
            chats: 0,
            last_message_at: None,
        }
    }

    /// Whole days since the mirror last reached its cell (or, never having
    /// reached it, since its first run), when that is past the mailbox's 30.
    pub fn gap_days(&self, now: u64) -> Option<u64> {
        let since = self.last_contact_at.unwrap_or(self.since);
        let away = now.saturating_sub(since);
        (away > MAILBOX_SECONDS).then_some(away / DAY)
    }

    /// The write at `at`: the gap is judged before contact advances, so a
    /// mirror that reaches its cell again after 30 days still reports the
    /// days it was away; contact advances only while it is online (M5).
    pub fn tick(&mut self, at: u64) -> Option<u64> {
        self.updated_at = at;
        let gap = self.gap_days(at);
        if self.connected {
            self.last_contact_at = Some(at);
        }
        gap
    }
}

/// How `flare mirror status` judges the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Fresh,
    /// Not rewritten for three intervals: the process is not running.
    Stale,
    /// Its last write was a clean stop: the process is not running.
    Stopped,
    /// No contact with the cell for over 30 days: history may be lost.
    Gap,
    /// Its device was removed (M6): this outranks every other verdict.
    Removed,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Stopped => "stopped",
            Self::Gap => "gap",
            Self::Removed => "removed",
        }
    }
}

pub fn staleness(now: u64, status: &Status, interval: Duration) -> Verdict {
    if status.state == MirrorState::Removed {
        Verdict::Removed
    } else if status.gap_days(now).is_some() {
        Verdict::Gap
    } else if status.state == MirrorState::Stopping {
        Verdict::Stopped
    } else if now.saturating_sub(status.updated_at) > interval.as_secs().saturating_mul(3) {
        Verdict::Stale
    } else {
        Verdict::Fresh
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// The file as last written; `None` when there is none.
pub fn read(dir: &Path) -> Result<Option<Status>, Out> {
    let bytes = match std::fs::read(path(dir)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Out::error("failed", format!("cannot read {FILE}"))),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| Out::error("invalid", format!("{FILE} is not a mirror status")))
}

/// Writes the file owner-only under a temporary name, then renames it over
/// the old one, so a reader sees the old file or the new, never half.
pub fn write_atomic(dir: &Path, status: &Status) -> Result<(), Out> {
    let failed = || Out::error("failed", format!("cannot write {FILE}"));
    let json = serde_json::to_vec(status).map_err(|_| failed())?;
    let temporary = dir.join(format!("{FILE}.tmp"));
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed()),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary).map_err(|_| failed())?;
    file.write_all(&json)
        .and_then(|()| file.sync_all())
        .map_err(|_| failed())?;
    std::fs::rename(&temporary, path(dir)).map_err(|_| failed())
}

/// Marks the directory as a mirror's, once and for good, when it is linked
/// as one (M2).
pub fn mark(dir: &Path) -> Result<(), Out> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(dir.join(MARK))
        .and_then(|file| file.sync_all())
        .map_err(|_| Out::error("failed", format!("cannot write {MARK}")))
}

/// Whether the directory was linked as a mirror's.
pub fn marked(dir: &Path) -> bool {
    dir.join(MARK).exists()
}

/// Whether the group or others may reach into the directory (M4); a
/// directory that does not exist yet is made owner-only.
pub fn exposed(dir: &Path) -> Result<bool, Out> {
    let metadata = match std::fs::metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(Out::error(
                "failed",
                format!("cannot read {}", dir.display()),
            ));
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(metadata.permissions().mode() & 0o077 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Ok(false)
    }
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
