//! The cell's `seat` notice: an engagement's invite was declined or expired
//! with nobody in the room (docs/guidelines/agents.md A10;
//! docs/guidelines/keys.md K13). Plain JSON `{"selector", "state"}` that
//! names nothing else. A device that holds that invite for that room
//! records it, and a sponsor's device closes the unjoined room; the cell
//! already deleted the invite, so nothing is withdrawn. A notice for a
//! selector this device does not hold is passed over.

use serde::Deserialize;

use super::Effects;
use crate::net::mailbox::Item;
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::engagements::{self, Ended, Role, Stage};
use crate::store::{account, chats};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    selector: String,
    state: String,
}

pub(super) fn received(
    session: &mut Session,
    item: &Item,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let conn = session.store.conn();
    let notice = serde_json::from_slice::<Notice>(&item.bytes)
        .ok()
        .and_then(|notice| Some((notice.selector, Ended::parse(&notice.state)?)));
    let chat = match item.group_id.as_deref() {
        Some(group_id) => chats::by_group(conn, group_id)?,
        None => None,
    };
    let held = match (&notice, &chat) {
        (Some((selector, ended)), Some(chat)) => engagements::by_selector(conn, selector)?
            .filter(|room| room.mls_id == chat.mls_group_id)
            .map(|room| (room, *ended)),
        _ => None,
    };
    let person = session.agent.is_none();
    session.save(|tx| {
        account::set_since(tx, item.seq)?;
        let (Some((room, ended)), Some(chat)) = (held, chat) else {
            return Ok(Vec::new());
        };
        engagements::set_ended(tx, &room.mls_id, ended)?;
        if person && room.role == Role::Sponsor && room.stage == Stage::Open {
            effects.queued |= crate::engagement::queue_close(tx, &chat.id)?;
        }
        crate::engagement::host_events::ended(tx, &room, &chat, ended)?;
        Ok(vec![Event::ChatsChanged, Event::EngagementsChanged])
    })
}
