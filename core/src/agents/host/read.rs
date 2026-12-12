//! Agent host projections under the live MLS room boundary (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A1, A4; docs/guidelines/text.md T1–T3).

mod receipts;
mod room;

pub(super) use room::sender;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{
    HostConversation, HostCursor, HostError, HostMessage, HostRead, authenticated, authorize,
    authorized_chat, room_card_in_group,
};
use crate::agent_card::{AgentCard, Role};
use crate::clock::unix_seconds;
use crate::engine::{Core, Loaded};
use crate::mls;
use crate::outcome::ChatKind;
use crate::session::{AgentSelf, Session};
use crate::store::{
    StoreError, chats, host_activity, host_engagements, host_holds, host_settings, members,
};
use crate::text::clean_name;
use room::Room;

impl Core {
    pub async fn host_conversations(&self) -> HostRead<Vec<HostConversation>> {
        self.host_read(|session, host| {
            let conn = session.store.conn();
            let now = unix_seconds();
            scoped_rooms(session, host, Vec::new(), |rooms, chat, card, _group| {
                let setting = host_settings::get(conn, &chat.mls_group_id).map_err(unavailable)?;
                let with_sponsor = chat.kind == ChatKind::Agent;
                let title = if with_sponsor {
                    members::list(conn, &chat.id)
                        .map_err(unavailable)?
                        .into_iter()
                        .find(|member| {
                            member.identity == host.sponsor
                                && member.kind == members::MemberKind::Person
                        })
                        .and_then(|member| member.name)
                        .and_then(|name| clean_name(&name))
                        .unwrap_or_else(|| "Sponsor".to_owned())
                } else {
                    chat.name
                        .as_deref()
                        .and_then(clean_name)
                        .unwrap_or_else(|| "Conversation".to_owned())
                };
                rooms.push(HostConversation {
                    chat_id: chat.id,
                    title,
                    people: chat.people,
                    agents: chat.agents,
                    with_sponsor,
                    roles: card.roles,
                    send_without_asking: with_sponsor
                        || host_settings::allows_direct(&setting, now),
                    mentions_only: setting.mentions_only,
                });
                Ok(())
            })
        })
        .await
    }

    pub async fn host_messages(
        &self,
        chat_id: &str,
        since: Option<i64>,
        limit: u32,
    ) -> HostRead<Vec<HostMessage>> {
        self.host_read(|session, host| {
            let chat = authorized_chat(session, chat_id, host)?;
            let group = load_room(session, &chat)?;
            read_card(&group, host)?;
            let mut room = Room::new(session.store.conn(), &chat, session.me())?;
            room.messages(since.unwrap_or_default(), Some(limit.clamp(1, 100)), false)
        })
        .await
    }

    /// Private CLI bootstrap: positions only, before starting the mailbox.
    /// Actual reads always check the live transport and the Read capability.
    pub async fn host_cursor(&self) -> HostRead<HostCursor> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        if session.agent.is_none() {
            return Err(HostError::NotAllowed);
        }
        let mut cursor = watermarks(session.store.conn())?;
        // Engagement events resume where a harness was last handed them,
        // and every receipt still kept is handed out again.
        cursor.engagement = host_engagements::positions(session.store.conn())
            .map_err(unavailable)?
            .1;
        cursor.receipt = 0;
        Ok(cursor)
    }

    /// What arrived after `cursor`. An agent without Read is handed only
    /// its own receipts: how each of its sends ended, nothing of a room.
    /// Receipts are `consumer`'s alone, whatever the agent may read.
    pub async fn host_new_since(
        &self,
        cursor: HostCursor,
        consumer: &str,
    ) -> HostRead<(Vec<HostMessage>, HostCursor)> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        let host = authenticated(session)?;
        let conn = session.store.conn();
        let mut messages = Vec::new();
        if host.card.allows(Role::Read) {
            let mut activity = Vec::new();
            scoped_rooms(session, host, (), |(), chat, _card, group| {
                let agents_answer_people_only = chat.kind == ChatKind::Group
                    && mls::group_state(group)
                        .ok_or(HostError::Unavailable)?
                        .agents_answer_people_only;
                let mut room = Room::new(conn, &chat, session.me())?;
                messages.extend(room.messages(cursor.message, None, agents_answer_people_only)?);
                activity.extend(room.answers(cursor.activity)?);
                if chat.kind == ChatKind::Agent {
                    activity.extend(room.verdicts(cursor.activity, &host.sponsor)?);
                }
                Ok(())
            })?;
            activity.extend(super::engagement::events(session, host, cursor.engagement)?);
            messages.sort_unstable_by_key(|message| message.order);
            activity.sort_unstable_by_key(|event| event.order);
            messages.append(&mut activity);
        }
        messages.extend(receipts::receipts(conn, host, consumer, cursor.receipt)?);
        Ok((messages, watermarks(conn)?))
    }

    async fn host_read<T>(
        &self,
        work: impl FnOnce(&Session, &AgentSelf) -> HostRead<T>,
    ) -> HostRead<T> {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Err(HostError::Unavailable);
        };
        let host = authorize(session, Role::Read)?;
        work(session, host)
    }
}

fn load_room(session: &Session, chat: &chats::Chat) -> HostRead<MlsGroup> {
    session
        .mls
        .load_group(&chat.mls_group_id)
        .map_err(|_| HostError::Unavailable)?
        .filter(|group| group.is_active())
        .ok_or(HostError::NoSuchChat)
}

fn read_card(group: &MlsGroup, host: &AgentSelf) -> HostRead<AgentCard> {
    let card = room_card_in_group(group, host)?;
    if !card.allows(Role::Read) {
        return Err(HostError::NotAllowed);
    }
    Ok(card)
}

fn scoped_rooms<T>(
    session: &Session,
    host: &AgentSelf,
    mut result: T,
    mut project: impl FnMut(&mut T, chats::Chat, AgentCard, &MlsGroup) -> HostRead<()>,
) -> HostRead<T> {
    let conn = session.store.conn();
    for chat in chats::list(conn).map_err(unavailable)? {
        if !host.can_list(&chat) {
            continue;
        }
        match load_room(session, &chat).and_then(|group| {
            let card = read_card(&group, host)?;
            Ok((group, card))
        }) {
            Ok((group, card)) => project(&mut result, chat, card, &group)?,
            Err(HostError::NoSuchChat | HostError::NotAllowed) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(result)
}

fn watermarks(conn: &Connection) -> HostRead<HostCursor> {
    let (message, activity) = host_activity::watermarks(conn).map_err(unavailable)?;
    let (engagement, _) = host_engagements::positions(conn).map_err(unavailable)?;
    let receipt = host_holds::receipt_position(conn).map_err(unavailable)?;
    Ok(HostCursor {
        message,
        activity,
        engagement,
        receipt,
    })
}

fn unavailable(_: StoreError) -> HostError {
    HostError::Unavailable
}
