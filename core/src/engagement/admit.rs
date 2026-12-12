//! A member's side of an engagement's join and close, after MLS checked
//! the commit (mls::admit_external, mls::check_lifecycle;
//! docs/guidelines/agents.md A8, A10; docs/guidelines/keys.md K13). The
//! join marks the seat taken on every member; on a sponsor's device it
//! starts the room's lifetime and owes the sponsor a notice of who joined,
//! drawn once their name is known, with their verification state (UC7).
//! A join this device refused leaves it at the old epoch while the cell
//! moved on: the room is closed here, read-only.

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{verify_grant, verify_lander};
use crate::clock::unix_seconds;
use crate::codec::unb64url;
use crate::contacts::member_id;
use crate::mls::group_state;
use crate::outcome::{Event, Verification};
use crate::session::{Failure, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::chats::{self, Chat};
use crate::store::engagements::{self, Role};
use crate::store::{StoreError, account, contacts, members};

const DAY: u64 = 86_400;

/// After any commit this device merged in a room: the remembered state
/// follows the group's, and a room the group closed is closed here.
pub(crate) fn committed(
    tx: &Connection,
    chat: &Chat,
    group: &MlsGroup,
) -> Result<Vec<Event>, StoreError> {
    let Some(engagement) = group_state(group).and_then(|state| state.engagement) else {
        return Ok(Vec::new());
    };
    let remembered = engagements::room(tx, &chat.mls_group_id)?;
    if remembered.as_ref() != Some(&engagement) {
        engagements::remember_room(tx, &chat.mls_group_id, &engagement)?;
    }
    let flipped = engagement.closed && remembered.is_none_or(|room| !room.closed);
    let row_closed = engagement.closed && engagements::set_closed(tx, &chat.mls_group_id)?;
    Ok(if flipped || row_closed {
        vec![Event::ChatsChanged, Event::EngagementsChanged]
    } else {
        Vec::new()
    })
}

/// `joiner` took the seat. A sponsor's device closes the room a lifetime
/// from now (or at the grant's end, if sooner); the others at the grant's
/// end. `person`: this is a person's device, not the agent's host.
pub(crate) fn admitted(
    tx: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    joiner: &[u8; 32],
    person: bool,
) -> Result<(), StoreError> {
    let Some(room) = engagements::room_row(tx, &chat.mls_group_id)? else {
        return Ok(());
    };
    let grant_end = group_state(group)
        .and_then(|state| state.engagement)
        .and_then(|engagement| verify_grant(&unb64url(&engagement.grant)?).ok())
        .map(|(grant, _)| grant.closes_at);
    let sponsor = room.role == Role::Sponsor;
    let lifetime = room
        .lander
        .as_deref()
        .filter(|_| sponsor)
        .and_then(|wire| verify_lander(wire).ok())
        .map(|(lander, _)| unix_seconds().saturating_add(u64::from(lander.lifetime_days) * DAY));
    let closes_at = match (grant_end, lifetime) {
        (Some(end), Some(lifetime)) => Some(end.min(lifetime)),
        (end, lifetime) => end.or(lifetime),
    };
    engagements::joined(tx, &chat.mls_group_id, joiner, closes_at, person && sponsor)?;
    if !person {
        super::host_events::joined(tx, chat, false)?;
    }
    Ok(())
}

/// A commit the cell ordered that this device refused: an external one in
/// an engagement room leaves the room closed here; anything else is passed
/// over as before.
pub(crate) fn refused(
    session: &mut Session,
    chat: &Chat,
    bytes: &[u8],
    seq: u64,
) -> Result<Vec<Event>, Failure> {
    session.mls.rollback()?;
    let external = crate::mls::is_external_commit(bytes);
    session.save(|tx| {
        account::set_since(tx, seq)?;
        if !external || engagements::room(tx, &chat.mls_group_id)?.is_none() {
            return Ok(Vec::new());
        }
        engagements::set_closed(tx, &chat.mls_group_id)?;
        super::host_events::closed(tx, chat)?;
        Ok(vec![Event::ChatsChanged, Event::EngagementsChanged])
    })
}

/// A join to tell the sponsor about.
pub(crate) struct JoinNotice {
    pub chat: Chat,
    pub mls_id: Vec<u8>,
    pub name: String,
    /// The joiner's handle when it is proved and checked: a verified
    /// contact's. `None` reads "not verified".
    pub handle: Option<String>,
}

/// The join notices owed whose joiner this device can now name (from
/// their profile, or as a contact); each is marked drawn as it is read.
pub(crate) fn join_notices(tx: &Connection) -> Result<Vec<JoinNotice>, StoreError> {
    let mut out = Vec::new();
    for room in engagements::notices(tx)? {
        let Some(joiner) = room.joiner else {
            continue;
        };
        let chat_id = match room.room_chat_id {
            Some(chat_id) => Some(chat_id),
            None => visible_chat_id(tx, &room.mls_id)?,
        };
        let Some(chat) = chat_id
            .map(|id| chats::by_id(tx, &id))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        let contact = contacts::by_id(tx, &member_id(&joiner))?;
        let named = members::names(tx, &chat.id)?.remove(&joiner).flatten();
        let Some(name) = contact
            .as_ref()
            .and_then(|contact| contact.name.clone())
            .or(named)
        else {
            continue;
        };
        let handle = contact
            .filter(|contact| {
                matches!(
                    contact.verification,
                    Verification::Verified | Verification::Automatic
                )
            })
            .and_then(|contact| contact.handle);
        engagements::notice_drawn(tx, &room.mls_id)?;
        out.push(JoinNotice {
            chat,
            mls_id: room.mls_id,
            name,
            handle,
        });
    }
    Ok(out)
}
