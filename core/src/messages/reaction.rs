//! One reaction per authenticated actor and message, and who they are when
//! someone asks (ARCHITECTURE.md D10; docs/guidelines/delivery.md D2; app.md
//! F2, F3; envelopes.md E3).

use crate::Core;
use crate::agents::agent_panel;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, sha256};
use crate::content::{Body, Envelope};
use crate::member_id;
use crate::outcome::{Event, React, ReactionActor, ReactionActors, Sender};
use crate::session::{Failure, Session};
use crate::store::{account, chats, chats::Chat, members, messages, outbox, reactions};

/// Who reacted is read a page at a time, and only when someone asks.
const ACTOR_PAGE: usize = 50;

pub(crate) fn valid_emoji(emoji: &str) -> bool {
    (1..=16).contains(&emoji.len())
        && emoji
            .chars()
            .all(|ch| !ch.is_ascii_alphanumeric() && !ch.is_control() && !ch.is_whitespace())
}

impl Core {
    pub async fn react(&self, chat_id: &str, message_id: &str, emoji: Option<&str>) -> React {
        if emoji.is_some_and(|emoji| !valid_emoji(emoji)) {
            return React::Invalid;
        }
        let saved = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Err(Failure::Policy);
                }
                let Some(chat) = chats::by_id(session.store.conn(), chat_id)? else {
                    return Ok(None);
                };
                if chat.group_id.is_none()
                    || chat.state != chats::ChatState::Active
                    || crate::engagement::closed_in(session.store.conn(), &chat)?
                {
                    return Err(Failure::Policy);
                }
                let Some(target) = messages::get(session.store.conn(), chat_id, message_id)?
                    .filter(|target| target.message.system.is_none() && !target.message.retracted)
                else {
                    return Ok(None);
                };
                let me = session.identity;
                let (message, changed) = session.save(|tx| {
                    let last = reactions::last_at(tx, chat_id, message_id, &me)?;
                    let now = unix_millis();
                    let at = last.map_or(now, |last| now.max(last.saturating_add(1)));
                    let id = new_id();
                    let changed = reactions::set(tx, chat_id, message_id, &me, emoji, at, &id)?;
                    if changed {
                        let envelope = Envelope::new(
                            id,
                            at,
                            Body::Reaction {
                                target: message_id.to_owned(),
                                emoji: emoji.unwrap_or_default().to_owned(),
                                remove: emoji.is_none(),
                            },
                        );
                        let bytes = envelope
                            .to_bytes()
                            .map_err(|_| crate::store::StoreError::Db)?;
                        outbox::queue_message(tx, chat_id, None, &bytes, unix_seconds())?;
                    }
                    Ok((super::render_one(tx, &chat, &me, &target)?, changed))
                })?;
                Ok(Some((message, changed)))
            })
            .await;
        match saved {
            Ok(Some((message, changed))) => {
                if changed {
                    self.inner.wake.notify_one();
                    self.emit(Event::MessagesChanged {
                        chat_id: chat_id.to_owned(),
                        messages: vec![message.clone()],
                    });
                }
                React::Ok { message }
            }
            Ok(None) => React::NotFound,
            Err(_) => React::Failed,
        }
    }

    /// Up to 50 members who react to one message with `emoji`, oldest
    /// reaction first, each labelled as this chat knows them: a historical
    /// name, `mine` for this account, an agent's badge. `cursor` is the
    /// previous page's `next_cursor`, valid only for the same chat, message,
    /// emoji and reaction list; after any change it is `Invalid` and the
    /// list starts again. A message that is gone, deleted for me or
    /// everyone, a system line or due is `Unavailable` on every page; a chat
    /// this person cannot open, or an agent's session, is `NotFound`.
    pub async fn reaction_actors(
        &self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
        cursor: Option<&str>,
    ) -> ReactionActors {
        if !valid_emoji(emoji) {
            return ReactionActors::Invalid;
        }
        self.with_session(|session| actors_page(session, chat_id, message_id, emoji, cursor))
            .await
            .unwrap_or(ReactionActors::Failed)
    }
}

fn actors_page(
    session: &Session,
    chat_id: &str,
    message_id: &str,
    emoji: &str,
    cursor: Option<&str>,
) -> Result<ReactionActors, Failure> {
    if session.agent.is_some() {
        return Ok(ReactionActors::NotFound);
    }
    let conn = session.store.conn();
    let now = unix_millis();
    let Some(chat) = chats::listed_by_id(conn, chat_id, now)? else {
        return Ok(ReactionActors::NotFound);
    };
    if messages::visible(conn, chat_id, message_id, now)?
        .filter(|target| target.message.system.is_none() && !target.message.retracted)
        .is_none()
    {
        return Ok(ReactionActors::Unavailable);
    }
    let Some((rows, next_cursor)) =
        actor_rows(conn, chat_id, message_id, emoji, cursor, ACTOR_PAGE)?
    else {
        return Ok(ReactionActors::Invalid);
    };
    let names = crate::chats::names(conn, &chat)?;
    let has_agents = members::has_agent_history(conn, chat_id)?;
    let me = session.me();
    let mut actors = Vec::with_capacity(rows.len());
    for reactor in &rows {
        let mut sender = Sender {
            id: member_id(reactor),
            name: names.get(reactor).cloned().flatten(),
            agent: None,
        };
        if has_agents && let Some(badge) = agent_panel::historical_badge(conn, &chat, &me, reactor)?
        {
            sender.name = Some(badge.label.clone());
            sender.agent = Some(Box::new(badge));
        }
        actors.push(ReactionActor {
            sender,
            mine: *reactor == me,
        });
    }
    Ok(ReactionActors::Ok {
        actors,
        next_cursor,
    })
}

/// The reactors on one page and the continuation after it, if more follow.
type ActorPage = (Vec<[u8; 32]>, Option<String>);

/// One page of reactors, or `None` when `cursor` was not issued for this
/// chat, message, emoji and reaction list as it stands now: a list that
/// changed between pages is refused rather than skipping or repeating a
/// member.
fn actor_rows(
    conn: &rusqlite::Connection,
    chat_id: &str,
    message_id: &str,
    emoji: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Option<ActorPage>, crate::store::StoreError> {
    let version = reactions::version(conn, chat_id, message_id)?;
    let issue = |offset: usize| continuation(chat_id, message_id, emoji, &version, offset);
    // Only a full page's end is ever issued, and only while someone lies
    // past it: a cursor at zero, mid-page or at or past the end (an empty
    // list included) was never issued, whatever its tag says.
    let offset = match cursor {
        None => 0,
        Some(text) => match text
            .split_once('.')
            .filter(|(offset, _)| !offset.is_empty() && offset.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|(offset, _)| offset.parse::<usize>().ok())
            .filter(|offset| *offset > 0 && offset.is_multiple_of(limit) && issue(*offset) == text)
        {
            Some(offset) => offset,
            None => return Ok(None),
        },
    };
    let (rows, more) = reactions::actors(conn, chat_id, message_id, emoji, offset, limit)?;
    if offset > 0 && rows.is_empty() {
        return Ok(None);
    }
    let next = offset.saturating_add(rows.len());
    Ok(Some((rows, more.then(|| issue(next)))))
}

/// An opaque position sealed to its list: a digest of the chat, message,
/// emoji, every reaction row's state and the position itself. The webview
/// holds no reaction keys or envelope ids, so it cannot mint one.
fn continuation(
    chat_id: &str,
    message_id: &str,
    emoji: &str,
    version: &[u8; 32],
    offset: usize,
) -> String {
    let mut bytes = b"flare reaction actors v1\0".to_vec();
    for part in [chat_id, message_id, emoji] {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part.as_bytes());
    }
    bytes.extend_from_slice(version);
    bytes.extend_from_slice(&(offset as u64).to_be_bytes());
    format!("{offset}.{}", b64url(&sha256(&bytes)[..16]))
}

pub(crate) struct IncomingReaction<'a> {
    pub target: &'a str,
    pub emoji: &'a str,
    pub remove: bool,
    pub at: u64,
    pub id: &'a str,
}

pub(crate) fn receive_reaction(
    session: &mut Session,
    chat: &Chat,
    actor: &[u8; 32],
    seq: u64,
    incoming: IncomingReaction<'_>,
) -> Result<Vec<Event>, Failure> {
    let me = session.me();
    session.save(|tx| {
        account::set_since(tx, seq)?;
        if !(valid_emoji(incoming.emoji) || incoming.remove && incoming.emoji.is_empty())
            || incoming.at == 0
            || i64::try_from(incoming.at).is_err()
            || !crate::history::valid_message_id(incoming.id)
        {
            return Ok(Vec::new());
        }
        let Some(target) = messages::get(tx, &chat.id, incoming.target)?
            .filter(|target| target.message.system.is_none() && !target.message.retracted)
        else {
            return Ok(Vec::new());
        };
        let emoji = (!incoming.remove).then_some(incoming.emoji);
        if !reactions::set(
            tx,
            &chat.id,
            incoming.target,
            actor,
            emoji,
            incoming.at,
            incoming.id,
        )? {
            return Ok(Vec::new());
        }
        Ok(vec![Event::MessagesChanged {
            chat_id: chat.id.clone(),
            messages: vec![super::render_one(tx, chat, &me, &target)?],
        }])
    })
}

#[cfg(test)]
mod tests;
