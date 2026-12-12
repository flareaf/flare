//! Restore the session from SQLCipher while its profile writer is held
//! (docs/guidelines/envelopes.md E2, delivery.md D2 and cells.md C2).

use std::sync::Arc;

use tokio::time::Instant;

use super::{Core, Loaded};
use crate::lock::WriterLock;
use crate::mls::Mls;
use crate::net::CellAddr;
use crate::secrets::SecretError;
use crate::session::{Net, Session};
use crate::store::{Store, account, mls_rows, outbox};
use crate::vault::Decoded;

impl Core {
    pub(super) async fn load(
        &self,
        slot: &mut Option<Session>,
        writer: &WriterLock,
        until: Option<Instant>,
    ) -> Loaded {
        #[cfg(any(target_os = "ios", all(test, unix)))]
        if !matches!(
            super::writer::ExclusiveWriter::relocation_pending(&self.inner.settings.data_dir),
            Ok(false)
        ) {
            return Loaded::Unavailable;
        }
        if let Some(loaded) = self.reload_wipe_marker(writer) {
            return loaded;
        }
        let vault = self.read_vault_record().await;
        if self.load_interrupted(until) {
            return Loaded::Unavailable;
        }
        let vault = match vault {
            Ok(Some(Decoded::Current(vault))) => vault,
            Ok(Some(Decoded::Upgraded(vault))) if self.inner.vault_read_only => vault,
            Ok(Some(Decoded::Upgraded(vault))) => {
                match self.write_vault(&vault, writer).await {
                    Ok(()) => (),
                    Err(SecretError::Locked) => return Loaded::Locked,
                    Err(SecretError::Unavailable) => return Loaded::Unavailable,
                }
                if self.load_interrupted(until) {
                    return Loaded::Unavailable;
                }
                vault
            }
            Ok(None) => return self.load_agent(slot, writer, until).await,
            Err(SecretError::Locked) => return Loaded::Locked,
            Err(SecretError::Unavailable) => return Loaded::Unavailable,
        };
        let path = self.db_path();
        // Keys without a store: the app's data went and the keychain stayed.
        // Nothing can be resumed without its groups; a new account replaces
        // the keys.
        if !path.exists() {
            return Loaded::None;
        }
        let Ok(mut store) = Store::open_locked(&path, &vault.store_key, writer) else {
            return Loaded::Unavailable;
        };
        match crate::store::deletion::state(store.conn()) {
            Ok(None) => (),
            Ok(Some(_)) => {
                self.inner.erasure.set_pending(true);
                return Loaded::Unavailable;
            }
            Err(_) => return Loaded::Unavailable,
        }
        let account = match account::get(store.conn()) {
            Ok(Some(account)) => account,
            Ok(None) => return Loaded::None,
            Err(_) => return Loaded::Unavailable,
        };
        let cell = self.account_cell(&account);
        let now = self.inner.retry_clock.seconds();
        let me = vault.identity.verifying_key().to_bytes();
        let Ok((deleted, forgotten)) = store.tx(|tx| {
            if account.cell_base.as_deref() != Some(cell.base.as_str()) {
                account::set_cell_base(tx, &cell)?;
            }
            outbox::restore_waits(tx, now)?;
            crate::store::history::incoming::restore_waits(tx, now)?;
            crate::store::requests::asks_expire(tx, crate::clock::unix_seconds())?;
            let deleted = crate::messages::timer::sweep_on_open(tx, crate::clock::unix_millis())?;
            crate::store::history::outgoing::restore_waits(tx, now)?;
            // No previous session's Wi-Fi report may start a transfer: the
            // app reports the network it sees once it is shown again. A view
            // kept from before shows each row that now waits for a tap.
            let forgotten = crate::media::prefs::forget_network(tx)?
                .into_iter()
                .map(|(chat, message)| crate::media::download::cache_event(tx, chat, &message, &me))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((deleted, forgotten))
        }) else {
            return Loaded::Unavailable;
        };
        if deleted {
            let _ = crate::store::search::optimize(store.conn());
        }
        let Ok(rows) = mls_rows::load(store.conn()) else {
            return Loaded::Unavailable;
        };
        let Ok(mls) = Mls::new(&vault.identity, &vault.device, rows) else {
            return Loaded::Unavailable;
        };
        let Ok(net) = Net::new(cell, vault.device.clone(), account.device_id.clone()) else {
            return Loaded::Unavailable;
        };
        net.set_access_lost(account.access_lost);
        let signup_server;
        let server = if let Some(server) = account.server.as_deref() {
            server
        } else {
            signup_server = self.signup_name_for(&account.cell_host);
            &signup_server
        };
        // Another account or a reload: nothing earlier keeps preview authority.
        #[cfg(feature = "private-link-previews")]
        self.inner.previews.clear();
        self.bind_cell(net.client.cell(), Some(server));
        *slot = Some(Session {
            store,
            mls,
            net: Arc::new(net),
            identity: me,
            reach_key: Some(crate::reach_key::ReachKey::new(vault.identity.as_bytes())),
            request_key: Some(zeroize::Zeroizing::new(vault.identity.to_scalar_bytes())),
            agent: None,
            maintenance: self.inner.maintenance.clone(),
        });
        // Told once the session is in place, while its lock is still held.
        for event in forgotten {
            self.emit(event);
        }
        self.inner.approving.wake.notify_one();
        self.inner.wake.notify_one();
        self.inner.maintenance_wake.notify_one();
        Loaded::Ready
    }

    pub(crate) fn account_cell(&self, account: &account::Account) -> CellAddr {
        let host = &account.cell_host;
        if let Some(configured) = self.configured_cell(host) {
            return configured;
        }
        match account.cell_base.as_ref() {
            Some(base) => CellAddr {
                host: host.clone(),
                base: base.clone(),
            },
            None => CellAddr::https(host),
        }
    }

    pub(crate) fn load_interrupted(&self, until: Option<Instant>) -> bool {
        *self.inner.lifecycle.borrow() || until.is_some_and(|until| Instant::now() >= until)
    }
}
