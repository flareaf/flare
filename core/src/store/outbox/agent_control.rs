//! Queue room-control traffic separately from the application messages
//! held by Q31 (ARCHITECTURE.md §6; docs/guidelines/delivery.md D15–D17).

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use super::{StoreError, new_id};
use crate::agents::AgentPackage;
use crate::content::{Body, Envelope};
use crate::store::{agent_votes::Binding, sql_uint};

#[derive(Deserialize, Serialize)]
pub(crate) struct ProposalWork<P = AgentPackage> {
    pub agent_key: [u8; 32],
    pub epoch: u64,
    pub package: P,
}

pub(crate) fn queue_proposal(
    conn: &Connection,
    chat_id: &str,
    binding: &Binding,
    package: &AgentPackage,
    now: u64,
) -> Result<(), StoreError> {
    let row = ProposalWork {
        agent_key: binding.agent_key,
        epoch: binding.epoch,
        package,
    };
    let bytes = serde_json::to_vec(&row).map_err(|_| StoreError::Db)?;
    insert(conn, chat_id, "proposal", &bytes, now)
}

pub(crate) fn queue_control(
    conn: &Connection,
    chat_id: &str,
    envelope: &Envelope,
    now: u64,
) -> Result<(), StoreError> {
    control_epoch(&envelope.body)?;
    let bytes = envelope.to_bytes().map_err(|_| StoreError::Db)?;
    insert(conn, chat_id, "control", &bytes, now)
}

/// An encrypted proposal disclosure becomes stale as soon as its epoch
/// moves. Other typed control items can be resealed after a normal race.
pub(crate) fn control_is_current(plaintext: &[u8], epoch: u64) -> Result<bool, StoreError> {
    let envelope = Envelope::from_bytes(plaintext).map_err(|_| StoreError::Db)?;
    Ok(control_epoch(&envelope.body)?.is_none_or(|required| required == epoch))
}

fn control_epoch(body: &Body) -> Result<Option<u64>, StoreError> {
    match body {
        Body::AgentOffer(offer) => Ok(Some(offer.epoch)),
        Body::AgentConsent { .. }
        | Body::HeldSend { .. }
        | Body::SendVerdict { .. }
        | Body::AgentSetting { .. }
        | Body::AppSignOut {}
        | Body::AgentStatus { .. }
        | Body::EngagementRequest(_)
        | Body::EngagementReady(_)
        | Body::EngagementRefused(_)
        | Body::EngagementDone {} => Ok(None),
        // Ordinary user content can never bypass the personal send hold.
        _ => Err(StoreError::Db),
    }
}

fn insert(
    conn: &Connection,
    chat_id: &str,
    kind: &str,
    bytes: &[u8],
    now: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO outbox (key, chat_id, kind, plaintext, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![new_id(), chat_id, kind, bytes, sql_uint(now)?],
    )?;
    Ok(())
}
