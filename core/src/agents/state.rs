//! Share agent state only with authenticated sibling devices and queue the
//! exact agent's removal (ARCHITECTURE.md §6, D12; agents.md A4; envelopes.md E2).

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::agent_card::{self, MAX_CARD};
use crate::clock::unix_millis;
use crate::codec::{b64url, unb64url};
use crate::content::{AccountNotice, Body, Envelope};
use crate::credential::{self, Kind};
use crate::link::address_host;
use crate::outcome::{Notice, NoticeKind};
use crate::store::{
    StoreError,
    agents::{self, State, StoredAgent},
    chats, outbox,
};
use crate::sync::commit::CommitIntent;

pub(super) fn queue_notice(
    conn: &Connection,
    row: &StoredAgent,
    event: NoticeKind,
) -> Result<(), StoreError> {
    // The same account can observe one revocation from several devices.
    // Its encrypted notice has one stable id regardless of which saw it first.
    let mut id = Sha256::new();
    id.update(b"flare own agent notice v1\0");
    id.update(event.as_str().as_bytes());
    id.update(row.key);
    let at = if event == NoticeKind::AgentPaired {
        row.created_at.saturating_mul(1000)
    } else {
        unix_millis()
    };
    crate::own::queue(
        conn,
        &Envelope::new(
            b64url(&id.finalize()[..16]),
            at,
            Body::AccountNotice(AccountNotice {
                event: event.as_str().into(),
                name: row.label.clone(),
                approved_on: row.approved_on.clone(),
                device_id: Some(row.id.clone()),
                agent_key: Some(b64url(&row.key)),
                agent_card: row.card.as_deref().map(b64url),
                agent_credential: row.envelope.as_deref().map(b64url),
            }),
        ),
    )?;
    Ok(())
}

/// Only an exact bound key is eligible. Repeat revocations report the
/// outstanding group count without appending another intent per group.
pub(super) fn revoke_in(
    conn: &Connection,
    id: &str,
    key: &[u8; 32],
    now: u64,
) -> Result<u32, StoreError> {
    let row = agents::by_id(conn, id)?.ok_or(StoreError::Db)?;
    if &row.key != key {
        return Err(StoreError::Db);
    }
    let chats = agents::chats_holding(conn, key)?;
    if agents::revoke(conn, id)? {
        queue_removals(conn, key, &chats, now)?;
    }
    u32::try_from(chats.len()).map_err(|_| StoreError::Db)
}

// Only the exact 1:1 becomes read-only immediately. Ordinary groups keep
// their composer while the cell fences off delivery to the revoked agent.
pub(super) fn queue_removals(
    conn: &Connection,
    key: &[u8; 32],
    chats: &[String],
    now: u64,
) -> Result<(), StoreError> {
    if !chats.is_empty() {
        let intent = CommitIntent::RemoveAgents {
            agents: vec![b64url(key)],
        };
        for chat in chats {
            conn.execute(
                "UPDATE chats SET can_post = 0 WHERE id = ?1 AND kind = 'agent' AND peer_identity = ?2",
                rusqlite::params![chat, key.as_slice()],
            )?;
            outbox::queue_intent(conn, chat, &intent, now)?;
        }
    }
    Ok(())
}

pub(crate) fn receive_notice(
    conn: &Connection,
    sponsor: &[u8; 32],
    notice: &Notice,
    body: &AccountNotice,
) -> Result<Option<bool>, StoreError> {
    let Some(id) = notice
        .device_id
        .as_deref()
        .filter(|id| address_host(id).is_some())
    else {
        return Ok(None);
    };
    let Some(key) = body
        .agent_key
        .as_deref()
        .and_then(unb64url)
        .and_then(|key| <[u8; 32]>::try_from(key).ok())
    else {
        return Ok(None);
    };
    let bound = agents::by_id(conn, id)?;
    if bound.as_ref().is_some_and(|row| row.key != key)
        || agents::by_key(conn, &key)?.is_some_and(|row| row.id != id)
    {
        return Ok(None);
    }
    let card = if let Some(text) = &body.agent_card {
        if text.len() > (MAX_CARD * 4).div_ceil(3) {
            return Ok(None);
        }
        let Some(bytes) = unb64url(text) else {
            return Ok(None);
        };
        let Ok(card) = agent_card::verify(&bytes) else {
            return Ok(None);
        };
        if card.agent_key() != Ok(key) || card.sponsor_key() != Ok(*sponsor) {
            return Ok(None);
        }
        Some((bytes, card))
    } else {
        None
    };
    let at = notice.at / 1000;
    match notice.event {
        NoticeKind::DeviceLinked
        | NoticeKind::KeyLogForeignBinding
        | NoticeKind::KeyLogServerFreed
        | NoticeKind::KeyLogVrfKey => Ok(None),
        NoticeKind::AgentPaired => {
            let Some((bytes, card)) = card else {
                return Ok(None);
            };
            let Some(envelope) = body
                .agent_credential
                .as_deref()
                .filter(|text| text.len() == (credential::LEN * 4).div_ceil(3))
                .and_then(unb64url)
            else {
                return Ok(None);
            };
            let Ok(proof) = credential::verify(&envelope) else {
                return Ok(None);
            };
            if proof.kind != Kind::Agent
                || proof.identity_key != *sponsor
                || proof.subject_key != key
                || proof.not_after != Some(card.expires_at)
                || i64::try_from(card.expires_at).is_err()
            {
                return Ok(None);
            }
            let row = StoredAgent {
                id: id.to_owned(),
                key,
                label: card.shown_label(),
                card: Some(bytes),
                envelope: Some(envelope),
                chat_id: chats::agent_chat(conn, &key)?.map(|chat| chat.id),
                state: State::Active,
                needs_renewal: false,
                expires_at: card.expires_at,
                last_seen_at: None,
                approved_on: notice.approved_on.clone(),
                tried_at: None,
                created_at: at,
            };
            if bound
                .as_ref()
                .is_some_and(|row| row.state == State::Revoked)
            {
                return Ok(None);
            }
            agents::upsert(conn, &row)?;
            Ok(Some(false))
        }
        NoticeKind::AgentRevoked => {
            let chats = if bound.is_some() {
                revoke_in(conn, id, &key, at)?
            } else {
                let expires_at = card.as_ref().map_or(0, |(_, card)| card.expires_at);
                let row = StoredAgent {
                    id: id.to_owned(),
                    key,
                    label: notice.name.clone(),
                    card: card.map(|(bytes, _)| bytes),
                    envelope: None,
                    chat_id: None,
                    state: State::Revoked,
                    needs_renewal: false,
                    expires_at,
                    last_seen_at: None,
                    approved_on: notice.approved_on.clone(),
                    tried_at: None,
                    created_at: at,
                };
                agents::upsert(conn, &row)?;
                let chats = agents::chats_holding(conn, &key)?;
                queue_removals(conn, &key, &chats, at)?;
                u32::try_from(chats.len()).map_err(|_| StoreError::Db)?
            };
            Ok(Some(chats > 0))
        }
    }
}

/// Only a verified, projected 1:1 with the exact agent completes admission.
pub(crate) fn finish_chat(
    conn: &Connection,
    chat_id: &str,
    sponsor: &[u8; 32],
    now: u64,
) -> Result<bool, StoreError> {
    let chat = chats::by_id(conn, chat_id)?.ok_or(StoreError::Db)?;
    if chat.kind != crate::outcome::ChatKind::Agent || !chat.can_post {
        return Ok(false);
    }
    let key: [u8; 32] = chat
        .peer_identity
        .as_deref()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(StoreError::Db)?;
    let Some(mut row) = agents::by_key(conn, &key)? else {
        return Ok(false);
    };
    if row.state == State::Revoked {
        chats::set_can_post(conn, chat_id, false)?;
        return Ok(false);
    }
    let activated = row.state == State::Joining || row.chat_id.is_none();
    if activated {
        if !agents::set_chat(conn, &row.id, chat_id, State::Active)? {
            return Ok(false);
        }
        agents::clear_admission_material(conn, &row.id)?;
        row.state = State::Active;
        row.chat_id = Some(chat_id.to_owned());
    }
    Ok(super::manage::queue_held_renewal(conn, &row, sponsor, now)? || activated)
}
