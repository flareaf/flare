//! The directory's VRF key (docs/guidelines/keys.md K5, K6; cells.md C4): a seed in FLARE_VRF_KEY, made once, pinned in the database, never logged; its public half is the log's first leaf.
//!
//! The key is apart from the cell key: rotating the cell key must not move
//! every slot, and a leaked cell key must not name the handles. A cell that
//! is not the directory reads no VRF key and makes none.

use std::io;
use std::path::Path;
use std::sync::Arc;

use flare_vrf::{OUTPUT_LEN, PROOF_LEN, SecretKey};
use zeroize::Zeroizing;

use crate::cell_key::{read_seed, seed_file};
use crate::config::{Config, ConfigError};
use crate::error::{ApiError, ApiResult};
use crate::state::StartError;
use crate::store::SqliteStore;

/// The secret half and the public key. No `Debug`; the secret half is
/// zeroized when dropped.
pub struct VrfKey {
    secret: SecretKey,
    public: [u8; 32],
}

impl VrfKey {
    /// Reads the 32-byte seed at `path`, or makes it when no file is there.
    pub fn load_or_create(path: &Path) -> io::Result<VrfKey> {
        seed_file(path).map(VrfKey::from_seed)
    }

    /// Reads the 32-byte seed at `path`; a missing file is `NotFound`, and
    /// none is made.
    pub fn load(path: &Path) -> io::Result<VrfKey> {
        read_seed(path).map(VrfKey::from_seed)
    }

    fn from_seed(seed: Zeroizing<[u8; 32]>) -> VrfKey {
        let secret = SecretKey::from_seed(&seed);
        let public = secret.public().to_bytes();
        VrfKey { secret, public }
    }

    pub fn public(&self) -> [u8; 32] {
        self.public
    }

    /// The proof and the output for `input`.
    pub fn prove(&self, input: &[u8]) -> ApiResult<([u8; PROOF_LEN], [u8; OUTPUT_LEN])> {
        self.secret.prove(input).ok_or(ApiError::Internal("vrf"))
    }
}

/// The VRF key at start: none on a cell that is not the directory. On the
/// directory the key its database pinned, read from `FLARE_VRF_KEY`; at its
/// first start, on a log with no leaf, the file there, or a new one, is
/// pinned. Beside a missing file, another key, or leaves and no pin (a key
/// made now would not be leaf 0's) the directory does not start, and makes
/// nothing. A key that is the cell key `cell_public` is refused: a leaked
/// cell key must not name the handles.
pub fn open(
    config: &Config,
    store: &SqliteStore,
    directory: bool,
    cell_public: &[u8; 32],
) -> Result<Option<Arc<VrfKey>>, StartError> {
    if !directory {
        return Ok(None);
    }
    let files = || (config.vrf_key.clone(), config.db.clone());
    let named = |error: io::Error| io::Error::new(error.kind(), format!("FLARE_VRF_KEY: {error}"));
    let key = if store.pin_vrf_key(None)?.is_none() {
        if store.holds_log_leaves()? {
            let (key, db) = files();
            return Err(ConfigError::MissingVrfKey { db, key }.into());
        }
        VrfKey::load_or_create(&config.vrf_key).map_err(named)?
    } else {
        match VrfKey::load(&config.vrf_key) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (key, db) = files();
                return Err(ConfigError::MissingVrfKey { db, key }.into());
            }
            Err(error) => return Err(named(error).into()),
        }
    };
    // With one seed in both files, ECVRF's secret scalar is Ed25519's.
    if &key.public == cell_public {
        return Err(ConfigError::Invalid {
            name: "FLARE_VRF_KEY",
            reason: "must not be the cell key",
        }
        .into());
    }
    if store.pin_vrf_key(Some(&key.public))? != Some(key.public) {
        let (key, db) = files();
        return Err(ConfigError::WrongVrfKey { db, key }.into());
    }
    Ok(Some(Arc::new(key)))
}
