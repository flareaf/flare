//! Why the settings were refused (docs/guidelines/cells.md C4): the
//! variable and the rule it breaks, or the key file a database needs and
//! does not have, never a value.

use std::fmt;
use std::path::PathBuf;

/// Why the settings were refused. It names the variable, never its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Invalid {
        name: &'static str,
        reason: &'static str,
    },
    /// The database has been used and the key it was used with is gone.
    MissingCellKey { db: PathBuf, key: PathBuf },
    /// The key beside the database is not the one it was first served with.
    WrongCellKey { db: PathBuf, key: PathBuf },
    /// The directory's database pinned a VRF key and its file is gone, or
    /// holds key-log leaves and no VRF key: a key made now would not be
    /// the one the log's first leaf names.
    MissingVrfKey { db: PathBuf, key: PathBuf },
    /// The VRF key beside the directory's database is not the one it pinned.
    WrongVrfKey { db: PathBuf, key: PathBuf },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Invalid { name, reason } => write!(f, "{name} {reason}"),
            ConfigError::MissingCellKey { db, key } => write!(
                f,
                "database {} exists but the cell key {} is missing: restore the key, do not create a new one",
                db.display(),
                key.display()
            ),
            ConfigError::WrongCellKey { db, key } => write!(
                f,
                "the cell key {} is not the key database {} belongs to: restore the key that was backed up with it",
                key.display(),
                db.display()
            ),
            ConfigError::MissingVrfKey { db, key } => write!(
                f,
                "database {} pinned a VRF key or holds key-log leaves, but the VRF key {} is missing or was never pinned: restore the key, do not create a new one",
                db.display(),
                key.display()
            ),
            ConfigError::WrongVrfKey { db, key } => write!(
                f,
                "the VRF key {} is not the key database {} pinned: restore the key that was backed up with it",
                key.display(),
                db.display()
            ),
        }
    }
}

impl std::error::Error for ConfigError {}
