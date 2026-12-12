//! The cell's signing key (docs/guidelines/cells.md C4; ARCHITECTURE.md D14):
//! an Ed25519 seed in the file `FLARE_CELL_KEY`, created once with mode 0600
//! and refused when anyone but its owner can read it. Only the public half
//! and signatures leave this module: the seed has no `Debug` and reaches no
//! log and no error. The seed file's rules (`read_seed`, `seed_file`) keep
//! the directory's VRF key too (`keylog::vrf_key`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use rand::RngCore;
use rand::rngs::OsRng;
use zeroize::Zeroizing;

/// The 32-byte seed in the key file at `path`, refused when anyone but
/// its owner can read it or it is not 32 bytes. A missing file is
/// `NotFound`, and nothing is made.
pub(crate) fn read_seed(path: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
    // The file's bytes are wiped on every path out, as the seed is.
    let bytes = Zeroizing::new(fs::read(path)?);
    // A key its group or anyone else can read is not a secret, and a cell
    // that uses it would not say so.
    if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        let reason = "the key file must be its owner's alone (chmod 600)";
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    if bytes.len() != seed.len() {
        let reason = "the key file must hold exactly 32 bytes";
        return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
    }
    seed.copy_from_slice(&bytes);
    Ok(seed)
}

/// `read_seed`, or a new seed written to `path`, mode 0600, when no file
/// is there.
pub(crate) fn seed_file(path: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
    match read_seed(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut seed = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(seed.as_mut());
            // `create_new` fails when the file appeared meanwhile: two
            // programs starting at once must not each keep their own key.
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(seed.as_ref())?;
            Ok(seed)
        }
        read => read,
    }
}

/// The key a cell signs with: key-log heads, and what it sends other cells.
pub struct CellKey(SigningKey);

impl CellKey {
    /// Reads the 32-byte seed at `path`, or creates it when no file is
    /// there.
    pub fn load_or_create(path: &Path) -> io::Result<CellKey> {
        Ok(CellKey(SigningKey::from_bytes(&*seed_file(path)?)))
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.0.verifying_key()
    }

    /// The public key as `GET /v1/cell` prints it: base64url, no padding.
    pub fn public_key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.verifying_key().as_bytes())
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use ed25519_dalek::Signature;

    use super::*;

    #[test]
    fn creates_a_key_with_mode_0600() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cell.key");
        CellKey::load_or_create(&path)?;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&path)?.len(), 32);
        Ok(())
    }

    #[test]
    fn loads_the_same_key_again() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cell.key");
        let created = CellKey::load_or_create(&path)?.public_key_b64();
        let loaded = CellKey::load_or_create(&path)?.public_key_b64();
        assert_eq!(created, loaded);
        assert_eq!(created.len(), 43);
        Ok(())
    }

    /// A file with these bytes that only its owner can read.
    fn private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
        fs::write(path, bytes)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }

    #[test]
    fn refuses_a_key_of_the_wrong_length() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cell.key");
        private_file(&path, &[7u8; 31])?;
        let kind = CellKey::load_or_create(&path)
            .err()
            .map(|error| error.kind());
        assert_eq!(kind, Some(io::ErrorKind::InvalidData));
        assert_eq!(fs::read(&path)?.len(), 31);
        Ok(())
    }

    #[test]
    fn refuses_a_key_others_can_read() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cell.key");
        private_file(&path, &[7u8; 32])?;
        for mode in [0o640, 0o604, 0o644] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            let kind = CellKey::load_or_create(&path)
                .err()
                .map(|error| error.kind());
            assert_eq!(kind, Some(io::ErrorKind::PermissionDenied), "{mode:o}");
        }
        // Read-only for its owner is as private as 0600.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        assert!(CellKey::load_or_create(&path).is_ok());
        Ok(())
    }

    #[test]
    fn signs_with_the_key_it_publishes() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let key = CellKey::load_or_create(&dir.path().join("cell.key"))?;
        let signature = Signature::from_bytes(&key.sign(b"head"));
        key.verifying_key().verify_strict(b"head", &signature)?;
        assert!(
            key.verifying_key()
                .verify_strict(b"tail", &signature)
                .is_err()
        );
        Ok(())
    }
}
