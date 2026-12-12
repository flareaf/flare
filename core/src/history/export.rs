//! The sender's ordered Add, not an approved label or a clock supplied by
//! the new device, authorizes an export (ARCHITECTURE.md D12; E2/E4).

use std::sync::Arc;

use crate::clock::unix_millis;
use crate::codec::new_id;
use crate::content::{Body, Envelope};
use crate::device_book::registered_devices;
use crate::engine::Core;
use crate::outcome::Event;
use crate::session::{Failure, Net, Session};
use crate::store::{
    StoreError,
    history::{
        outgoing::{self, Phase},
        rows,
    },
    leaves, outbox,
};

use super::{
    Route, account_data,
    archive::{Archive, VERSION},
    can_export, contains, own_group,
    transfer::{self, TransferError},
};

enum Plan {
    Prepared(Route, Archive),
    Oversized,
}

pub(super) fn allowed(session: &Session, subject: &[u8; 32]) -> Result<bool, Failure> {
    if !session.net.registered() || session.net.subject_key() == *subject || !can_export(session)? {
        return Ok(false);
    }
    if leaves::admission_blocked(session.store.conn(), subject)? {
        return Ok(false);
    }
    Ok(own_group(session)?.is_some_and(|(_, group)| contains(&group, subject)))
}

impl Core {
    pub(super) async fn export_history(&self, subject: &[u8; 32]) -> Result<bool, Failure> {
        let Some((net, identity)) = self
            .with_session(|session| {
                if !allowed(session, subject)?
                    || !pending(session, subject, self.inner.retry_clock.seconds())?
                {
                    return Ok(None);
                }
                Ok(Some((Arc::clone(&session.net), session.identity)))
            })
            .await?
        else {
            return Ok(false);
        };
        let roster = match registered_devices(&net, &identity).await {
            Ok(roster) => roster,
            Err(error) => return self.defer_export(&net, subject, retry(&error)).await,
        };
        let Some(target) = roster
            .into_iter()
            .find(|device| &device.subject_key == subject)
        else {
            return self.retire_export(&net, subject).await;
        };
        let prepared = self
            .with_session(|session| {
                if !session.owns_active_net(&net)
                    || !allowed(session, subject)?
                    || !pending(session, subject, self.inner.retry_clock.seconds())?
                {
                    return Ok(None);
                }
                let Some((id, group)) = own_group(session)? else {
                    return Ok(None);
                };
                let conn = session.store.conn();
                let Some(chats) = rows::export_chats(conn)? else {
                    session.save(|tx| outgoing::fail_target(tx, subject))?;
                    return Ok(Some(Plan::Oversized));
                };
                let mut archive = Archive {
                    v: VERSION,
                    chats,
                    contacts: Vec::new(),
                    blocks: Vec::new(),
                    settings: Default::default(),
                };
                account_data::export(conn, &mut archive)?;
                Ok(Some(Plan::Prepared(
                    Route::new(session, id, &group)?,
                    archive,
                )))
            })
            .await?;
        let (route, archive) = match prepared {
            Some(Plan::Prepared(route, archive)) => (route, archive),
            Some(Plan::Oversized) => {
                self.emit(Event::DevicesChanged);
                return Ok(true);
            }
            None => return Ok(false),
        };
        let files = Arc::clone(&self.inner.erasure.media_files)
            .read_owned()
            .await;
        let pointer = match transfer::send(
            &route.net,
            &route.auth,
            self.inner.settings.data_dir.clone(),
            &target.device_id,
            subject,
            archive,
            files,
        )
        .await
        {
            Ok(pointer) => pointer,
            Err(TransferError::Retry(wait)) => return self.defer_export(&net, subject, wait).await,
            Err(TransferError::Gone) => return self.defer_export(&net, subject, 3).await,
            Err(TransferError::Invalid) => {
                self.with_session(|session| {
                    if session.owns_active_net(&net) {
                        session.save(|tx| outgoing::fail_target(tx, subject))?;
                    }
                    Ok(())
                })
                .await?;
                self.emit(Event::DevicesChanged);
                return Ok(true);
            }
        };
        match registered_devices(&net, &identity).await {
            Ok(devices)
                if !devices.iter().any(|device| {
                    device.subject_key == *subject && device.device_id == target.device_id
                }) =>
            {
                return self.retire_export(&net, subject).await;
            }
            Err(error) => return self.defer_export(&net, subject, retry(&error)).await,
            Ok(_) => (),
        }
        let queued = self
            .with_session(|session| {
                if !session.owns_active_net(&net)
                    || !allowed(session, subject)?
                    || !pending(session, subject, self.inner.retry_clock.seconds())?
                {
                    return Ok(false);
                }
                let Some((group_id, _)) = own_group(session)? else {
                    return Ok(false);
                };
                let blob_id = pointer.blob.blob_id.clone();
                let envelope = Envelope::new(new_id(), unix_millis(), Body::History(pointer));
                let plaintext = envelope.to_bytes().map_err(|_| Failure::State)?;
                session.save(|tx| {
                    outbox::queue_message(
                        tx,
                        &group_id,
                        None,
                        &plaintext,
                        crate::clock::unix_seconds(),
                    )?;
                    outgoing::queued(tx, subject, &blob_id, tx.last_insert_rowid())?;
                    Ok(true)
                })
            })
            .await?;
        if queued {
            self.inner.wake.notify_one();
            self.emit(Event::DevicesChanged);
        }
        Ok(queued)
    }

    async fn defer_export(
        &self,
        net: &Net,
        subject: &[u8; 32],
        wait: u64,
    ) -> Result<bool, Failure> {
        let now = self.inner.retry_clock.seconds();
        self.with_session(|session| {
            if !session.owns_active_net(net) {
                return Ok(false);
            }
            session.save(|tx| outgoing::backoff(tx, subject, now, wait.max(1)))?;
            Ok(true)
        })
        .await
    }

    async fn retire_export(&self, net: &Net, subject: &[u8; 32]) -> Result<bool, Failure> {
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(net) {
                    return Ok(false);
                }
                session.save(|tx| outgoing::retire(tx, subject))?;
                Ok(true)
            })
            .await?;
        if changed {
            self.emit(Event::DevicesChanged)
        }
        Ok(changed)
    }
}

fn pending(session: &Session, subject: &[u8; 32], retry_now: u64) -> Result<bool, StoreError> {
    let now = session.maintenance.now();
    Ok(
        outgoing::get(session.store.conn(), subject)?.is_some_and(|entry| {
            entry.phase == Phase::Pending
                && (entry.expedited || entry.due_at <= now)
                && entry.retry_at <= retry_now
        }),
    )
}

fn retry(error: &Failure) -> u64 {
    match error {
        Failure::Net(error) => error.retry_after().unwrap_or(3),
        _ => 3,
    }
}
