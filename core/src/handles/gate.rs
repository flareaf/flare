//! A proven key change pauses an ordinary send in a sensitive group until
//! this device confirms the contact or its membership changes (D11, Q6).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::mls::group_state;
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::chats::Chat;

// Member rows are the authenticated MLS projection, updated in the same
// transaction as the epoch. Historical/removed members cannot hold sends.
const CHANGED: &str = "SELECT k.id FROM members m JOIN contacts k ON k.identity = m.identity
    WHERE m.chat_id = ?1 AND m.left_at IS NULL AND m.kind = 'person' AND k.changed_key IS NOT NULL";

fn sensitive(group: &MlsGroup) -> bool {
    group_state(group).is_some_and(|state| state.sensitive)
}

pub(crate) fn waiting(session: &Session, chat: &Chat) -> Result<Vec<String>, Failure> {
    if chat.kind != ChatKind::Group || session.agent.is_some() {
        return Ok(Vec::new());
    }
    let mut changed =
        names(session.store.conn(), &chat.id).map_err(crate::store::StoreError::from)?;
    if changed.is_empty() {
        return Ok(changed);
    }
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
        .ok_or(Failure::Mls)?;
    if !sensitive(&group) {
        return Ok(Vec::new());
    }
    changed.sort_unstable();
    Ok(changed)
}

fn names(conn: &Connection, id: &str) -> rusqlite::Result<Vec<String>> {
    let mut query = conn.prepare_cached(CHANGED)?;
    query.query_map([id], |row| row.get(0))?.collect()
}

pub(crate) fn held_in(session: &Session, chat: &Chat, group: &MlsGroup) -> Result<bool, Failure> {
    if chat.kind != ChatKind::Group || session.agent.is_some() || !sensitive(group) {
        return Ok(false);
    }
    Ok(session
        .store
        .conn()
        .prepare_cached(CHANGED)
        .and_then(|mut query| query.exists([&chat.id]))
        .map_err(crate::store::StoreError::from)?)
}
