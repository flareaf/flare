//! Forward a copy without its source, respecting the source room's agent policy
//! (ARCHITECTURE.md §1, D10, §6; docs/guidelines/envelopes.md E1, E4, E6;
//! docs/guidelines/text.md T2, T5; wireframes 9.5, Q14).

use std::collections::HashMap;

use super::{queue_text, render_one};
use crate::agent_card;
use crate::agents::consent_gate;
use crate::chats::summary;
use crate::clock::unix_millis;
use crate::credential::Kind;
use crate::engine::{Core, Loaded};
use crate::mls::{self, AgentPolicy};
use crate::outcome::{ChatKind, Event, Forward, ForwardTarget, ForwardTargets};
use crate::session::{Failure, Session};
use crate::store::{StoreError, chats, messages};
use crate::text::MAX_TEXT_BYTES;
use crate::text::format::TextFormat;

impl Core {
    /// Lists sendable destinations and discloses which agents are present now.
    pub async fn forward_targets(&self, chat_id: &str, message_id: &str) -> ForwardTargets {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return ForwardTargets::Failed;
        };
        match targets(session, chat_id, message_id) {
            Ok(Some(targets)) => ForwardTargets::Ok { targets },
            Ok(None) => ForwardTargets::NotFound,
            Err(_) => ForwardTargets::Failed,
        }
    }

    /// Validates every selected chat before storing or queuing any copy.
    pub async fn forward(&self, chat_id: &str, message_id: &str, to: &[String]) -> Forward {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return Forward::Failed;
        };
        let events = match forward(session, chat_id, message_id, to) {
            Ok(events) => events,
            Err(outcome) => return outcome,
        };
        drop(guard);
        let count = events.len() as u32;
        if count != 0 {
            self.inner.wake.notify_one();
            for event in events {
                self.emit(event);
            }
            self.emit(Event::ChatsChanged);
        }
        Forward::Sent { count }
    }
}

fn targets(
    session: &Session,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<Vec<ForwardTarget>>, Failure> {
    let Some((stored, source_forbids)) = source(session, chat_id, message_id, |stored| {
        text_message(stored) || media_message(stored)
    })?
    else {
        return Ok(None);
    };
    let media = stored.has_attachments;
    let mut targets = Vec::new();
    for chat in chats::list(session.store.conn())? {
        if chat.id == chat_id {
            continue;
        }
        let Some((agents, held)) = destination_agents(session, &chat, media)? else {
            continue;
        };
        let allowed = refused(source_forbids, [(chat.id.as_str(), agents.as_slice())]).is_none();
        // A Q31-held room must first be unlocked in its own conversation.
        // Keep Q14 refusals visible with the agent disclosure.
        if allowed && held {
            continue;
        }
        targets.push(ForwardTarget {
            chat: summary(session, &chat)?,
            agents,
            allowed,
            timer: chat.timer,
        });
    }
    Ok(Some(targets))
}

fn forward(
    session: &mut Session,
    chat_id: &str,
    message_id: &str,
    to: &[String],
) -> Result<Vec<Event>, Forward> {
    let (stored, source_forbids) = source(session, chat_id, message_id, text_message)
        .map_err(|_| Forward::Failed)?
        .ok_or(Forward::NotFound)?;
    // A copy is a new send of the current readable source: only a format
    // this release knows travels with it, never author or origin metadata.
    let format = TextFormat::known(stored.text_format);
    let text = stored.message.text;
    let destinations =
        destinations(session, chat_id, to, source_forbids, false).map_err(|error| match error {
            DestinationError::NotAllowed(chat_id) => Forward::NotAllowed { chat_id },
            DestinationError::Failed => Forward::Failed,
        })?;
    let Some((last, rest)) = destinations.split_last() else {
        return Ok(Vec::new());
    };
    let me = session.identity;
    let at = unix_millis();
    session
        .save(|tx| {
            let copy = |chat: &chats::Chat, body| -> Result<Event, StoreError> {
                let draft = super::Draft {
                    text: body,
                    ..super::Draft::default()
                };
                let stored = queue_text(tx, chat, &me, draft, format, true, at, source_forbids)?;
                Ok(Event::MessagesChanged {
                    chat_id: chat.id.clone(),
                    messages: vec![render_one(tx, chat, &me, &stored)?],
                })
            };
            let mut events = Vec::with_capacity(destinations.len());
            for chat in rest {
                events.push(copy(chat, text.clone())?);
            }
            events.push(copy(last, text)?);
            Ok(events)
        })
        .map_err(|_| Forward::Failed)
}

pub(crate) enum DestinationError {
    NotAllowed(String),
    Failed,
}

/// Resolve the explicit selection in order, against the same roster as the
/// picker. Media must also pass consent before allocating any ciphertext.
pub(crate) fn destinations(
    session: &Session,
    from: &str,
    to: &[String],
    source_forbids: bool,
    media: bool,
) -> Result<Vec<chats::Chat>, DestinationError> {
    if to.is_empty() {
        return Ok(Vec::new());
    }
    u32::try_from(to.len()).map_err(|_| DestinationError::Failed)?;
    let listed = chats::list(session.store.conn()).map_err(|_| DestinationError::Failed)?;
    let mut visible: HashMap<_, _> = listed.iter().map(|chat| (chat.id.as_str(), chat)).collect();
    let mut selected = Vec::with_capacity(to.len());
    for id in to {
        let not_allowed = || DestinationError::NotAllowed(id.clone());
        if id == from {
            return Err(not_allowed());
        }
        // Removing it also rejects a second occurrence of the same id.
        let chat = visible.remove(id.as_str()).ok_or_else(not_allowed)?;
        let (agents, held) = destination_agents(session, chat, media)
            .map_err(|_| DestinationError::Failed)?
            .ok_or_else(not_allowed)?;
        if refused(source_forbids, [(id.as_str(), agents.as_slice())]).is_some() || held {
            return Err(not_allowed());
        }
        selected.push(chat.clone());
    }
    Ok(selected)
}

fn text_message(stored: &messages::Stored) -> bool {
    !stored.has_attachments
        && !stored.has_card
        && !stored.message.text.is_empty()
        && stored.message.text.len() <= MAX_TEXT_BYTES
}

pub(crate) fn media_message(stored: &messages::Stored) -> bool {
    stored.has_attachments && !stored.message.retracted
}

pub(crate) fn source(
    session: &Session,
    chat_id: &str,
    message_id: &str,
    accepts: impl FnOnce(&messages::Stored) -> bool,
) -> Result<Option<(messages::Stored, bool)>, Failure> {
    if session.agent.is_some() {
        return Ok(None);
    }
    let conn = session.store.conn();
    let Some(chat) = chats::by_id(conn, chat_id)?
        .filter(|chat| chat.group_id.is_some() && chat.state != chats::ChatState::Superseded)
    else {
        return Ok(None);
    };
    let Some(stored) = messages::get(conn, chat_id, message_id)?.filter(|stored| {
        let message = &stored.message;
        message.system.is_none()
            && accepts(stored)
            && message.expires_at.is_none_or(|at| at > unix_millis())
    }) else {
        return Ok(None);
    };
    let forbids = if chat.kind == ChatKind::Group {
        let group = session
            .mls
            .load_group(&chat.mls_group_id)?
            .ok_or(Failure::Mls)?;
        let state = mls::group_state(&group).ok_or(Failure::Mls)?;
        state.agents == AgentPolicy::Forbid
    } else {
        false
    };
    Ok(Some((stored, forbids)))
}

/// The current MLS tree, not the sponsor, local members view, or an open
/// proposal, tells us who can read the encrypted copy. Expiry alone does
/// not remove a leaf from the tree.
fn destination_agents(
    session: &Session,
    chat: &chats::Chat,
    media: bool,
) -> Result<Option<(Vec<String>, bool)>, Failure> {
    if chat.internal
        || chat.group_id.is_none()
        || chat.state != chats::ChatState::Active
        || !chat.can_post
    {
        return Ok(None);
    }
    if media && !crate::media::send::can_post(session.store.conn(), chat)? {
        return Ok(None);
    }
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(|group| group.is_active())
    else {
        return Ok(None);
    };
    let state = mls::group_state(&group);
    let own = group.own_leaf_node().ok_or(Failure::Mls)?;
    let actor = mls::admitted_leaf(own.credential(), own.signature_key().as_slice())?;
    if actor.kind != Kind::Device || actor.identity != session.identity {
        return Ok(None);
    }
    let valid_scope = match (chat.kind, &state) {
        (ChatKind::Person, None) => true,
        (ChatKind::Group, Some(state)) => state.agent_chat.is_none(),
        (ChatKind::Agent, Some(state)) => state.agent_chat.is_some(),
        _ => false,
    };
    if !valid_scope || state.is_some_and(|state| !state.may_post(&session.identity)) {
        return Ok(None);
    }
    let mut agents = Vec::new();
    for member in mls::members(&group) {
        let (_, leaf) = member?;
        if leaf.kind == Kind::Agent {
            let bytes =
                mls::card_bytes(group.extensions(), &leaf.subject_key)?.ok_or(Failure::Mls)?;
            let card = agent_card::verify(bytes).map_err(|_| Failure::Mls)?;
            agents.push(card.shown_label());
        }
    }
    if chat.kind == ChatKind::Agent && agents.is_empty() {
        return Ok(None);
    }
    let held = media && !agents.is_empty() && consent_gate::held_in(session, chat, &group)?;
    Ok(Some((agents, held)))
}

fn refused<'a>(
    source_forbids: bool,
    targets: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> Option<&'a str> {
    if !source_forbids {
        return None;
    }
    targets
        .into_iter()
        .find(|(_, agents)| !agents.is_empty())
        .map(|(chat_id, _)| chat_id)
}

#[cfg(test)]
mod tests {
    use super::refused;

    #[test]
    fn a_forbidding_source_refuses_the_first_chat_with_an_agent() {
        let targets = [
            ("person", vec![]),
            ("first-agent-chat", vec!["Deploybot".into()]),
            ("next-agent-chat", vec!["Agent".into()]),
        ];
        let view = || targets.iter().map(|(id, agents)| (*id, agents.as_slice()));
        assert_eq!(refused(true, view()), Some("first-agent-chat"));
        assert_eq!(refused(false, view()), None);
    }

    #[test]
    fn a_forbidding_source_still_forwards_to_people() {
        let targets = [("person", &[][..]), ("people-room", &[][..])];
        assert_eq!(refused(true, targets), None);
    }
}
