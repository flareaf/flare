//! The CLI's keychain: the file `<dir>/keys`, for terminals and agent hosts
//! without a usable OS keychain (ARCHITECTURE.md C4; core/src/secrets.rs).
//! The file is its owner's alone, as a cell's key is (docs/guidelines/
//! cells.md C4): it is written with mode 0600 and a file its group or anyone
//! else can read is refused before anything else runs. It holds the account's
//! secrets as core names them, never sent anywhere (docs/guidelines/keys.md
//! K1, K2; docs/guidelines/envelopes.md E2).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flare_core::secrets::{SecretError, SecretStore};
use zeroize::Zeroizing;

/// Why the key file cannot be used.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyFileError {
    /// Its group or others may read it, or it is not a plain file.
    Exposed(PathBuf),
    /// It could not be read.
    Unreadable(PathBuf),
}

/// `<dir>/keys`: a JSON object of item name to base64 value.
pub struct KeyFile {
    path: PathBuf,
    /// Held while a write replaces the file.
    write: Mutex<()>,
}

impl KeyFile {
    /// The key file in `dir`, refused when anyone but its owner may read
    /// it. A missing file is an empty keychain; it is made on first write.
    pub fn open(dir: &Path) -> Result<KeyFile, KeyFileError> {
        let path = dir.join("keys");
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_file() || exposed(&meta) => {
                return Err(KeyFileError::Exposed(path));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(KeyFileError::Unreadable(path)),
        }
        Ok(KeyFile {
            path,
            write: Mutex::new(()),
        })
    }

    fn load(&self) -> Result<BTreeMap<String, String>, SecretError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            Err(_) => return Err(SecretError::Unavailable),
        };
        serde_json::from_slice(&bytes).map_err(|_| SecretError::Unavailable)
    }

    /// Replaces the file whole: a sibling written with mode 0600, synced,
    /// then renamed over it, so a crash leaves the old file or the new one.
    fn store(&self, items: &BTreeMap<String, String>) -> Result<(), SecretError> {
        let bytes =
            Zeroizing::new(serde_json::to_vec(items).map_err(|_| SecretError::Unavailable)?);
        let staged = self.path.with_extension("new");
        let _ = fs::remove_file(&staged);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options.open(&staged).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
        if written
            .and_then(|()| fs::rename(&staged, &self.path))
            .is_err()
        {
            let _ = fs::remove_file(&staged);
            return Err(SecretError::Unavailable);
        }
        Ok(())
    }

    fn change(&self, edit: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<(), SecretError> {
        let _held = self.write.lock().map_err(|_| SecretError::Unavailable)?;
        let mut items = self.load()?;
        edit(&mut items);
        self.store(&items)
    }
}

#[cfg(unix)]
fn exposed(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o077 != 0
}

/// Elsewhere the file's ACL is the platform's; only its kind is checked.
#[cfg(not(unix))]
fn exposed(_meta: &fs::Metadata) -> bool {
    false
}

impl SecretStore for KeyFile {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>, SecretError> {
        let items = self.load()?;
        match items.get(name) {
            None => Ok(None),
            Some(value) => STANDARD
                .decode(value)
                .map(Some)
                .map_err(|_| SecretError::Unavailable),
        }
    }

    fn put(&self, name: &str, value: &[u8]) -> Result<(), SecretError> {
        let encoded = STANDARD.encode(value);
        self.change(|items| {
            items.insert(name.to_owned(), encoded);
        })
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        self.change(|items| {
            items.remove(name);
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn writes_owner_only_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let keys = KeyFile::open(dir.path()).unwrap();
        assert_eq!(keys.get("account"), Ok(None));
        keys.put("account", &[0, 1, 255]).unwrap();
        let mode = fs::metadata(dir.path().join("keys"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let again = KeyFile::open(dir.path()).unwrap();
        assert_eq!(again.get("account"), Ok(Some(vec![0, 1, 255])));
        again.delete("account").unwrap();
        assert_eq!(again.get("account"), Ok(None));
    }

    #[test]
    fn a_key_file_its_group_can_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        KeyFile::open(dir.path())
            .unwrap()
            .put("account", b"x")
            .unwrap();
        let path = dir.path().join("keys");
        for mode in [0o640, 0o604, 0o660] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                KeyFile::open(dir.path()).err(),
                Some(KeyFileError::Exposed(path.clone()))
            );
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(KeyFile::open(dir.path()).is_ok());
    }
}
