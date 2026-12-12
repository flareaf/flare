//! A private install-time barrier and ciphertext path rebase under the profile
//! writer (docs/app-push.md, "One writer"; docs/guidelines/envelopes.md E2).

use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::Path;

use rusqlite::config::DbConfig;
use zeroize::Zeroizing;

use super::ExclusiveWriter;
use crate::secrets::{SecretError, SecretStore};
use crate::store::{Store, StoreError};
use crate::vault::Vault;

const MARKER: &str = ".app-group-migration";

impl ExclusiveWriter {
    /// While this install-only marker exists, normal iOS loads cannot open
    /// this profile. Check it again under the writer before changing files.
    pub fn relocation_pending(dir: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(dir.join(MARKER)) {
            Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(true),
            Ok(_) => Err(ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Publish the barrier durably before moving any files into this profile.
    pub fn begin_relocation(&self) -> io::Result<()> {
        if !Self::relocation_pending(&self.dir)? {
            let mut create = OpenOptions::new();
            create.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut create, 0o600);
            create.open(self.dir.join(MARKER))?.sync_all()?;
        }
        self.sync_profile()
    }

    /// Rebase only this account's generated sealed media paths. The host must
    /// hold the relocation barrier until all of its account profiles commit.
    pub fn rebase_media(
        &self,
        legacy: &Path,
        secrets: &dyn SecretStore,
        vault_name: &str,
    ) -> io::Result<()> {
        let database = self.dir.join("flare.db");
        match fs::symlink_metadata(&database) {
            Ok(meta) if meta.is_file() => (),
            Ok(_) => return Err(ErrorKind::InvalidData.into()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        let value = secrets
            .get(vault_name)
            .map_err(|error| match error {
                SecretError::Locked => ErrorKind::WouldBlock,
                SecretError::Unavailable => ErrorKind::PermissionDenied,
            })?
            .map(Zeroizing::new)
            .ok_or(ErrorKind::PermissionDenied)?;
        // Relocation only rebases local media paths; normal load owns the
        // keychain rewrite for a legacy vault.
        let vault = Vault::decode(&value)
            .ok_or(ErrorKind::InvalidData)?
            .into_vault();
        let mut store = Store::open_locked(&database, &vault.store_key, &self.writer)
            .map_err(|_| ErrorKind::InvalidData)?;
        drop(vault);
        drop(value);
        // The normal UPDATE trigger retires old file bytes. This operation
        // changes only their address, so queuing them for GC would delete live
        // cache/staging data. Disable triggers only on this private connection.
        store
            .conn()
            .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)
            .map_err(|_| ErrorKind::InvalidData)?;
        store
            .tx(|tx| {
                for subdir in ["media", "blobs/outgoing"] {
                    let old = root(legacy, subdir)?;
                    let new = root(&self.dir, subdir)?;
                    for sql in REBASE {
                        tx.execute(sql, [&old, &new])?;
                    }
                }
                Ok(())
            })
            .map_err(|_| ErrorKind::InvalidData.into())
    }

    /// Make the relocated profile visible only after its path transaction and
    /// file moves have committed. A failed directory sync leaves the barrier.
    pub fn finish_relocation(&self) -> io::Result<()> {
        fs::remove_file(self.dir.join(MARKER))?;
        if let Err(error) = self.sync_profile() {
            self.begin_relocation()?;
            return Err(error);
        }
        Ok(())
    }

    fn sync_profile(&self) -> io::Result<()> {
        #[cfg(unix)]
        fs::File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

fn root(profile: &Path, subdir: &str) -> Result<String, StoreError> {
    let dir = profile.join(subdir);
    let path = dir.to_str().ok_or(StoreError::Db)?;
    Ok(format!("{path}{}", std::path::MAIN_SEPARATOR))
}

// Equality (not LIKE) requires the precise former root and generated name.
// The transfer id contains no separators. Existing destinations, sibling
// roots, and external files that happen to share a basename are untouched.
const REBASE: [&str; 3] = [
    "UPDATE attachments SET local_path = ?2 || transfer_id || '.sealed'
       WHERE local_path = ?1 || transfer_id || '.sealed' AND instr(transfer_id, '/') = 0",
    "UPDATE attachment_gc SET local_path = ?2 || transfer_id || '.sealed'
       WHERE local_path = ?1 || transfer_id || '.sealed' AND instr(transfer_id, '/') = 0",
    "UPDATE uploads SET path = ?2 || transfer_id || '.sealed'
       WHERE path = ?1 || transfer_id || '.sealed' AND instr(transfer_id, '/') = 0",
];

#[cfg(test)]
mod tests;
