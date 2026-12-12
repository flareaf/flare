//! Keep the pointer until its archive is durably merged. An interrupted
//! token read cannot consume the relay's last reader (delivery.md D2/D13).

use crate::engine::Core;
use crate::outcome::Event;
use crate::session::Failure;
use crate::store::history::incoming;

use super::{
    Route, own_group,
    pointer::HistoryPointer,
    receive,
    transfer::{self, TransferError},
};

#[derive(Default)]
struct Completion {
    imported: bool,
    reach_dirty: bool,
    receipt: bool,
    privacy_changed: bool,
}

impl Core {
    pub(super) async fn import_history(&self) -> Result<bool, Failure> {
        let planned = self
            .with_session(|session| {
                if !session.net.registered() {
                    return Ok(None);
                }
                let Some(work) =
                    incoming::work(session.store.conn(), self.inner.retry_clock.seconds())?
                else {
                    return Ok(None);
                };
                let Some((id, group)) = own_group(session)? else {
                    return Ok(None);
                };
                let pointer: HistoryPointer =
                    serde_json::from_slice(&work.packet).map_err(|_| Failure::State)?;
                let blob = session.net.open_history(&pointer).ok_or(Failure::State)?;
                Ok(Some((work.pointer, Route::new(session, id, &group)?, blob)))
            })
            .await?;
        let Some((id, route, blob)) = planned else {
            return Ok(false);
        };
        let archived = transfer::receive(&route.net, &route.auth, blob).await;
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(&route.net)
                    || own_group(session)?.is_none()
                    || !incoming::pending(session.store.conn(), &id)?
                {
                    return Ok(None);
                }
                match archived {
                    Ok(archive) => {
                        let account = session.account()?;
                        let identity = session.identity;
                        session.save(|tx| {
                            let restored = receive::import(tx, &account, &identity, archive)?;
                            incoming::finish(tx, &id, true)?;
                            Ok(Some(Completion {
                                imported: true,
                                reach_dirty: restored.reach_dirty,
                                privacy_changed: restored.privacy_changed,
                                ..Completion::default()
                            }))
                        })
                    }
                    Err(TransferError::Retry(wait)) => {
                        let now = self.inner.retry_clock.seconds();
                        // Round up at second resolution so a wake cannot retry
                        // before the full Retry-After has elapsed.
                        session.save(|tx| incoming::defer(tx, &id, now, wait.saturating_add(1)))?;
                        Ok(None)
                    }
                    Err(error @ (TransferError::Gone | TransferError::Invalid)) => {
                        let expired = matches!(error, TransferError::Gone);
                        session.save(|tx| {
                            incoming::finish(tx, &id, false)?;
                            if expired {
                                receive::queue_receipt(tx, &id, true)?;
                            }
                            Ok(Some(Completion {
                                receipt: expired,
                                ..Completion::default()
                            }))
                        })
                    }
                }
            })
            .await?;
        if let Some(completed) = changed {
            if completed.imported {
                self.inner.expiry_wake.notify_one();
                self.emit(Event::ChatsChanged)
            }
            if completed.reach_dirty {
                self.inner.reach_wake.notify_one()
            }
            if completed.receipt {
                self.inner.wake.notify_one()
            }
            if completed.privacy_changed {
                self.emit(Event::PrivacyChanged);
            }
            self.emit(Event::DevicesChanged);
        }
        Ok(true)
    }
}
