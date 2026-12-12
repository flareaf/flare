//! Install a verified agent host in SQLCipher. The sponsor's private key
//! never exists here (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2, E4).

use std::sync::Arc;

use tokio::time::Instant;
use zeroize::Zeroizing;

use super::{AGENT_ITEM, AgentVault, TOKEN_ITEM};
use crate::agents::pairing_payload::VerifiedReply;
use crate::clock::unix_seconds;
use crate::credential::{self, Kind};
use crate::engine::{Core, Loaded};
use crate::lock::WriterLock;
use crate::mls::Mls;
use crate::net::CellAddr;
use crate::secrets::{SecretError, SecretStore};
use crate::session::{AgentSelf, Failure, Net, Session};
use crate::store::{Store, account, agent_self, mls_rows, outbox};
use crate::vault::ITEM;

impl Core {
    /// Pairing never replaces an enrolled person, a host, or retained keys
    /// from an interrupted install. The CLI can choose another directory.
    pub(crate) async fn agent_pairing_available(&self) -> Result<bool, SecretError> {
        if self.db_path().exists() {
            return Ok(false);
        }
        Ok(!self.enrollment_keys_present().await?)
    }

    pub(crate) async fn enrollment_keys_present(&self) -> Result<bool, SecretError> {
        let secrets = Arc::clone(&self.inner.secrets);
        tokio::task::spawn_blocking(move || {
            for item in [ITEM, AGENT_ITEM, TOKEN_ITEM] {
                if read(&*secrets, item)?.is_some() {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
        .map_err(|_| SecretError::Unavailable)?
    }

    pub(crate) async fn install_agent(
        &self,
        cell: &CellAddr,
        id: &str,
        vault: &AgentVault,
        token: Zeroizing<String>,
        reply: &VerifiedReply,
    ) -> Result<(), Failure> {
        if crate::link::address_host(id) != Some(cell.host.as_str()) || token.is_empty() {
            return Err(Failure::Policy);
        }
        let mut slot = self.inner.session.lock().await;
        if slot.is_some() || *self.inner.lifecycle.borrow() {
            return Err(Failure::State);
        }
        let writer = self.try_writer().await.map_err(|_| Failure::State)?;
        if *self.inner.lifecycle.borrow() || self.reload_wipe_marker(&writer).is_some() {
            return Err(Failure::State);
        }
        let mls = Mls::for_agent(
            &vault.device,
            reply.credential_bytes.clone(),
            &reply.card_bytes,
            Vec::new(),
        )?;
        let secrets = Arc::clone(&self.inner.secrets);
        let encoded = vault.encode();
        let key_writer = writer.clone();
        let token = tokio::task::spawn_blocking(move || {
            let _writer = key_writer;
            if read(&*secrets, ITEM)?.is_some() {
                return Err(SecretError::Unavailable);
            }
            keep(&*secrets, AGENT_ITEM, &encoded)?;
            keep(&*secrets, TOKEN_ITEM, token.as_bytes())?;
            Ok(token)
        })
        .await
        .map_err(|_| Failure::State)?
        .map_err(|_| Failure::State)?;
        let net = Arc::new(Net::for_host(
            cell.clone(),
            vault.device.clone(),
            id.to_owned(),
            token,
        )?);

        if *self.inner.lifecycle.borrow() {
            return Err(Failure::State);
        }
        let store = Store::open_locked(&self.db_path(), &vault.store_key, &writer)?;
        let agent = AgentSelf {
            id: id.to_owned(),
            key: reply.envelope.subject_key,
            sponsor: reply.envelope.identity_key,
            card: reply.card.clone(),
            engagements: Default::default(),
        };
        let mut session = Session {
            store,
            mls,
            net,
            identity: agent.sponsor,
            agent: Some(agent),
            reach_key: None,
            request_key: None,
            maintenance: self.inner.maintenance.clone(),
        };
        let name = reply.card.shown_label();
        session.save(|tx| {
            account::insert(tx, &name, &cell.host, unix_seconds())?;
            account::set_cell_base(tx, cell)?;
            account::set_device(tx, id)?;
            account::set_server(
                tx,
                &self.inner.settings.server,
                std::slice::from_ref(&cell.host),
            )?;
            agent_self::insert(
                tx,
                id,
                &reply.envelope.identity_key,
                &reply.credential_bytes,
                &reply.card_bytes,
                reply.card.expires_at,
            )
        })?;
        *slot = Some(session);
        self.bind_cell(cell, Some(&self.inner.settings.server));
        drop(slot);
        self.inner.wake.notify_one();
        // The account is durable; run() also refills after any failed upload.
        let _ = self.refill().await;
        Ok(())
    }

    pub(crate) async fn load_agent(
        &self,
        slot: &mut Option<Session>,
        writer: &WriterLock,
        until: Option<Instant>,
    ) -> Loaded {
        let secrets = Arc::clone(&self.inner.secrets);
        let saved = tokio::task::spawn_blocking(move || {
            let seed = read(&*secrets, AGENT_ITEM)?;
            let token = read(&*secrets, TOKEN_ITEM)?;
            match (seed, token) {
                (None, None) => Ok(None),
                (Some(seed), Some(mut token)) if !token.is_empty() => {
                    let vault = AgentVault::decode(&seed).ok_or(SecretError::Unavailable)?;
                    let token =
                        String::from_utf8(std::mem::take(&mut *token)).map_err(|error| {
                            drop(Zeroizing::new(error.into_bytes()));
                            SecretError::Unavailable
                        })?;
                    Ok(Some((vault, Zeroizing::new(token))))
                }
                _ => Err(SecretError::Unavailable),
            }
        })
        .await;
        if self.load_interrupted(until) {
            return Loaded::Unavailable;
        }
        let (vault, token) = match saved {
            Ok(Ok(Some(keys))) => keys,
            Ok(Ok(None)) => return Loaded::None,
            Ok(Err(SecretError::Locked)) => return Loaded::Locked,
            _ => return Loaded::Unavailable,
        };
        let path = self.db_path();
        if !path.exists() {
            return Loaded::Unavailable;
        }
        let loaded = (|| {
            let mut store = Store::open_locked(&path, &vault.store_key, writer)?;
            let account = account::get(store.conn())?.ok_or(Failure::Store)?;
            let host = agent_self::get(store.conn())?.ok_or(Failure::Store)?;
            let proof = credential::verify(&host.envelope).map_err(|_| Failure::Policy)?;
            let key = vault.device.verifying_key().to_bytes();
            if account.device_id.as_deref() != Some(host.id.as_str())
                || crate::link::address_host(&host.id) != Some(account.cell_host.as_str())
                || proof.kind != Kind::Agent
                || proof.identity_key != host.sponsor
                || proof.subject_key != key
                || proof.not_after != Some(host.expires_at)
            {
                return Err(Failure::Policy);
            }
            let cell = self.account_cell(&account);
            let now = self.inner.retry_clock.seconds();
            let deleted = store.tx(|tx| {
                if account.cell_base.as_deref() != Some(cell.base.as_str()) {
                    account::set_cell_base(tx, &cell)?;
                }
                outbox::restore_waits(tx, now)?;
                crate::messages::timer::sweep_on_open(tx, crate::clock::unix_millis())
            })?;
            if deleted {
                let _ = crate::store::search::optimize(store.conn());
            }
            let rows = mls_rows::load(store.conn())?;
            let mls = Mls::restore_agent(&vault.device, host.envelope, &host.card, rows)?;
            let card = crate::agent_card::verify(&host.card).map_err(|_| Failure::Policy)?;
            if card.expires_at != host.expires_at {
                return Err(Failure::Policy);
            }
            let net = Arc::new(Net::for_host(cell, vault.device, host.id.clone(), token)?);
            net.set_access_lost(host.revoked);
            self.bind_cell(net.client.cell(), account.server.as_deref());
            let agent = AgentSelf {
                id: host.id,
                key,
                sponsor: host.sponsor,
                card,
                engagements: crate::store::engagements::rooms(store.conn())?
                    .into_iter()
                    .collect(),
            };
            Ok::<_, Failure>(Session {
                store,
                mls,
                net,
                identity: host.sponsor,
                agent: Some(agent),
                reach_key: None,
                request_key: None,
                maintenance: self.inner.maintenance.clone(),
            })
        })();
        match loaded {
            Ok(session) => {
                *slot = Some(session);
                self.inner.wake.notify_one();
                Loaded::Ready
            }
            Err(_) => Loaded::Unavailable,
        }
    }
}

fn read(secrets: &dyn SecretStore, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, SecretError> {
    Ok(secrets.get(name)?.map(Zeroizing::new))
}

/// Resume only the same authenticated in-process installation after a
/// partial keychain write. An unrelated keychain item is never replaced.
fn keep(secrets: &dyn SecretStore, name: &str, bytes: &[u8]) -> Result<(), SecretError> {
    match read(secrets, name)? {
        None => secrets.put(name, bytes),
        Some(current) if current.as_slice() == bytes => Ok(()),
        Some(_) => Err(SecretError::Unavailable),
    }
}
