//! Presentation and explicit history consent, never a recipient's authority
//! to bypass its older devices' clocks (ARCHITECTURE.md D12; app.md F3).

use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::device_book::registered_devices;
use crate::engine::Core;
use crate::net::NetError;
use crate::session::Failure;
use crate::store::{
    StoreError,
    history::{
        incoming,
        outgoing::{self, Phase},
    },
};
use crate::text::clean_name;

use super::{HistoryState, SendHistory, export::allowed, peers};

impl Core {
    pub async fn history_state(&self) -> HistoryState {
        match self.read_history_state().await {
            Ok(state) => state,
            Err(Failure::State) => HistoryState::None,
            Err(_) => HistoryState::Failed,
        }
    }

    async fn read_history_state(&self) -> Result<HistoryState, Failure> {
        let (net, identity) = match self
            .with_session(|session| {
                let conn = session.store.conn();
                if let Some(incoming) = incoming::state(conn)? {
                    match incoming.phase {
                        incoming::Phase::Waiting => {
                            return Ok(Err(HistoryState::Incoming {
                                due_at: incoming.due_at,
                            }));
                        }
                        incoming::Phase::Ready => return Ok(Err(HistoryState::Importing)),
                        incoming::Phase::Failed => return Ok(Err(HistoryState::Failed)),
                        incoming::Phase::Done => (),
                    }
                }
                if !session.net.registered() || outgoing::pending(conn)?.is_empty() {
                    return Ok(Err(HistoryState::None));
                }
                Ok(Ok((Arc::clone(&session.net), session.identity)))
            })
            .await?
        {
            Ok(info) => info,
            Err(state) => return Ok(state),
        };
        let roster = registered_devices(&net, &identity).await?;
        self.with_session(|session| {
            if !session.owns_active_net(&net) {
                return Ok(HistoryState::None);
            }
            if peers::waiting(session.store.conn())? {
                session.save(|tx| {
                    peers::reconcile(
                        tx,
                        roster
                            .iter()
                            .map(|device| (device.device_id.as_str(), &device.subject_key)),
                    )
                })?;
            }
            let conn = session.store.conn();
            for candidate in outgoing::pending(conn)? {
                let Some(device) = roster
                    .iter()
                    .find(|device| device.subject_key == candidate.subject)
                else {
                    continue;
                };
                if !allowed(session, &candidate.subject)? {
                    continue;
                }
                if candidate.phase == Phase::Failed {
                    return Ok(HistoryState::Failed);
                }
                let label: Option<String> = conn
                    .query_row(
                        "SELECT name FROM device_names WHERE device_id = ?1",
                        [&device.device_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                return Ok(HistoryState::Outgoing {
                    device: label
                        .as_deref()
                        .and_then(clean_name)
                        .unwrap_or_else(|| "New device".to_owned()),
                    device_id: device.device_id.clone(),
                    due_at: candidate.due_at,
                });
            }
            Ok(HistoryState::None)
        })
        .await
    }

    /// Only this user's action on a device that saw the target's Add can
    /// accelerate its durable, locally observed deadline.
    pub async fn send_history(&self, device_id: &str) -> SendHistory {
        match self.request_history(device_id).await {
            Ok(result) => result,
            Err(Failure::Net(NetError::AccessPaused)) => SendHistory::NotAllowed,
            Err(_) => SendHistory::Failed,
        }
    }

    async fn request_history(&self, device_id: &str) -> Result<SendHistory, Failure> {
        let (net, identity) = self
            .with_session(|session| Ok((Arc::clone(&session.net), session.identity)))
            .await?;
        if net.device_id().as_deref() == Some(device_id)
            || crate::link::address_host(device_id) != Some(net.client.cell().host.as_str())
        {
            return Ok(SendHistory::NotAllowed);
        }
        let roster = registered_devices(&net, &identity).await?;
        let Some(device) = roster.iter().find(|device| device.device_id == device_id) else {
            return Ok(SendHistory::NotAllowed);
        };
        let subject = device.subject_key;
        let result = self
            .with_session(|session| {
                if !session.owns_active_net(&net) || !allowed(session, &subject)? {
                    return Ok(SendHistory::NotAllowed);
                }
                if peers::waiting(session.store.conn())? {
                    session.save(|tx| {
                        peers::reconcile(
                            tx,
                            roster
                                .iter()
                                .map(|device| (device.device_id.as_str(), &device.subject_key)),
                        )
                    })?;
                }
                match outgoing::get(session.store.conn(), &subject)?.map(|row| row.phase) {
                    Some(Phase::Sent) => Ok(SendHistory::AlreadySent),
                    Some(Phase::Pending | Phase::Failed) => {
                        session.save(|tx| outgoing::expedite(tx, &subject))?;
                        Ok(SendHistory::Pending)
                    }
                    Some(Phase::Queued) => Ok(SendHistory::Pending),
                    _ => Ok(SendHistory::NotAllowed),
                }
            })
            .await?;
        if result != SendHistory::Pending {
            return Ok(result);
        }
        if let Ok(_turn) = self.inner.history_turn.try_lock() {
            self.export_history(&subject).await?;
            // Acceptance in the ordinary outbox transaction, not just a
            // finished upload, makes this command report Sent.
            if self.flush().await.is_ok() {
                let phase = self
                    .with_session(|session| {
                        Ok(outgoing::get(session.store.conn(), &subject)?.map(|row| row.phase))
                    })
                    .await?;
                if phase == Some(Phase::Sent) {
                    return Ok(SendHistory::Sent);
                }
                if phase == Some(Phase::Failed) {
                    return Ok(SendHistory::Failed);
                }
                if phase == Some(Phase::Retired) {
                    return Ok(SendHistory::NotAllowed);
                }
            }
        }
        self.inner.history_wake.notify_one();
        Ok(SendHistory::Pending)
    }
}
