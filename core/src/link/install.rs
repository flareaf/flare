//! Checkpoint a confirmed device install before registration. The keychain
//! stays first; a partial uninstalled attempt may leave an empty encrypted
//! store, but an installed or inaccessible account is never overwritten
//! (ARCHITECTURE.md D12; envelopes.md E2/E3; app.md F3).

use ed25519_dalek::SigningKey;

use super::{discovery::Roster, join::Opened};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::content::{Body, Envelope, Sync};
use crate::engine::Core;
use crate::lock::WriterLock;
use crate::secrets::SecretError;
use crate::session::Session;
use crate::store::{Store, account, link};
use crate::vault::Vault;

pub(super) enum InstallError {
    Locked,
    Failed,
}

impl From<SecretError> for InstallError {
    fn from(error: SecretError) -> Self {
        match error {
            SecretError::Locked => Self::Locked,
            SecretError::Unavailable => Self::Failed,
        }
    }
}

impl Core {
    /// The caller has the session lock and just observed `Loaded::None`.
    /// Authorization and cell discovery were checked when the offer opened;
    /// this function only does local work and does not register the device.
    pub(super) async fn install_link(
        &self,
        attempt_id: &str,
        device_name: &str,
        device: &SigningKey,
        opened: &Opened,
        roster: &Roster,
        writer: &WriterLock,
    ) -> Result<Session, InstallError> {
        let offer = &opened.details;
        let home = &opened.home;
        let path = self.db_path();
        let mut vault = Vault::linked(offer.identity_seed.as_bytes(), device.clone());
        let existing = if path.try_exists().map_err(|_| InstallError::Failed)? {
            let old = self.read_vault().await?.ok_or(InstallError::Failed)?;
            let store = Store::open_locked(&path, &old.store_key, writer)
                .map_err(|_| InstallError::Failed)?;
            if account::get(store.conn())
                .map_err(|_| InstallError::Failed)?
                .is_some()
            {
                return Err(InstallError::Failed);
            }
            // A crash after opening but before writing the account left a
            // valid empty store. Keep its cipher key instead of deleting it.
            vault.store_key = old.store_key;
            Some(store)
        } else {
            None
        };
        self.write_vault(&vault, writer).await?;
        let store = match existing {
            Some(store) => store,
            None => Store::open_locked(&path, &vault.store_key, writer)
                .map_err(|_| InstallError::Failed)?,
        };
        let mut session =
            Session::fresh(&vault, store, home.clone(), self.inner.maintenance.clone())
                .map_err(|_| InstallError::Failed)?;
        let packages =
            crate::account::new_packages(&session.mls, &home.host, crate::account::BATCH, true)
                .map_err(|_| InstallError::Failed)?;
        let now = unix_seconds();
        let history_now = session.maintenance.now();
        session
            .save(|tx| {
                account::insert(tx, &offer.account_name, &home.host, now)?;
                account::set_cell_base(tx, home)?;
                account::set_server(tx, &roster.server, &roster.hosts())?;
                crate::history::admission::waiting(tx, history_now)?;
                link::bind_install(
                    tx,
                    attempt_id,
                    &offer.own_group_id,
                    device_name,
                    &offer.approver_device_id,
                    &offer.approver,
                )?;
                let receipt = Envelope::new(
                    new_id(),
                    unix_millis(),
                    Body::Sync(Sync {
                        link_receipt: Some(b64url(&opened.sealed_digest)),
                        ..Sync::default()
                    }),
                );
                crate::own::queue(tx, &receipt)?;
                for package in &packages {
                    account::key_package_insert(tx, package, now)?;
                }
                Ok(())
            })
            .map_err(|_| InstallError::Failed)?;
        self.bind_cell(home, Some(&roster.server));
        Ok(session)
    }
}
