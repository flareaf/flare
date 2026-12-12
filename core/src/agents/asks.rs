//! Questions with buttons from agents and people alike, and each member's
//! answer, visible to all (ARCHITECTURE.md §6; roadmap decisions 3, 10;
//! docs/guidelines/text.md T1, T2).

mod answer;
mod projection;

use rusqlite::Connection;

use super::activity_outcome::{AnswerAsk, SendAsk};
use super::consent_gate;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::engine::{Core, Loaded};
use crate::outcome::{Event, Message};
use crate::session::{Failure, Session};
use crate::store::asks as rows;
use crate::store::chats::{self, Chat, ChatState};
use crate::store::messages::{self, State};
use crate::store::{StoreError, outbox};
use crate::text::{clean_name, clean_text, clip_received, trim_end_clusters, trim_start_clusters};
use answer::answer;
use projection::{needs_me, render, view_of};

pub(crate) use answer::AnswerSource;

pub(crate) use projection::{compactable, needing, view};
pub(crate) use rows::has_asks;

pub(crate) fn clean(question: &str, options: &[String]) -> Option<(String, Vec<String>)> {
    if !(2..=4).contains(&options.len()) {
        return None;
    }
    // A question is a card's one heading, not prose: no indentation and no
    // trailing spaces (T2), whole clusters of them, gone before the limit
    // is applied, so they use none of it.
    let cleaned = clean_text(question);
    let question = clip_received(trim_start_clusters(trim_end_clusters(&cleaned)).to_owned());
    if question.is_empty() {
        return None;
    }
    let mut cleaned = Vec::with_capacity(options.len());
    for option in options {
        let option = clean_name(option)?;
        if cleaned.contains(&option) {
            return None;
        }
        cleaned.push(option);
    }
    Some((question, cleaned))
}

/// The system's fixed app sign-in question is not a general Ask grant.
/// Verify the proven line and the exact private room before accepting it.
pub(crate) fn agent_can_ask(
    session: &Session,
    chat: &Chat,
    group: &openmls::prelude::MlsGroup,
    key: &[u8; 32],
    body: &Body,
) -> Result<bool, Failure> {
    let Some(card) = crate::mls::card_bytes(group.extensions(), key)?
        .and_then(|bytes| crate::agent_card::verify(bytes).ok())
    else {
        return Ok(false);
    };
    Ok(card.allows(crate::agent_card::Role::Ask)
        || super::host::app::matches_sign_in(&card, body)
            && super::held::own_agent(session.store.conn(), chat, group, &session.identity)?
                .is_some_and(|(agent, _)| &agent.key == key))
}

fn target(conn: &Connection, id: &str) -> Result<Option<Chat>, StoreError> {
    Ok(chats::by_id(conn, id)?.filter(|chat| chat.group_id.is_some()))
}

impl Core {
    /// Stores and queues an ask; it waits in the ordinary outbox for consent.
    pub async fn send_ask(&self, chat_id: &str, question: &str, options: Vec<String>) -> SendAsk {
        let Some((question, options)) = clean(question, &options) else {
            return SendAsk::Invalid;
        };
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return SendAsk::Failed;
        };
        let chat = match target(session.store.conn(), chat_id) {
            Ok(Some(chat)) => chat,
            Ok(None) => return SendAsk::NotFound,
            Err(_) => return SendAsk::Failed,
        };
        if session.agent.is_some() || chat.state != ChatState::Active || !chat.can_post {
            return SendAsk::NotAllowed;
        }
        let Ok(waiting) = consent_gate::waiting(session, &chat) else {
            return SendAsk::Failed;
        };
        let me = session.identity;
        let at = unix_millis();
        let wire = Envelope::new(new_id(), at, Body::Ask { question, options });
        let Ok(plaintext) = wire.to_bytes() else {
            return SendAsk::Failed;
        };
        let saved = session.save(|tx| {
            let author = Author {
                key: &me,
                is_agent: false,
                on_host: false,
                me: &me,
                id: wire.id,
                at,
            };
            let message =
                insert(tx, &chat, author, wire.body, State::Sending)?.ok_or(StoreError::Db)?;
            outbox::queue_message(tx, &chat.id, Some(&message.id), &plaintext, unix_seconds())?;
            Ok(message)
        });
        drop(guard);
        let Ok(message) = saved else {
            return SendAsk::Failed;
        };
        self.inner.wake.notify_one();
        let outcome = if waiting.is_empty() {
            SendAsk::Queued {
                message: message.clone(),
            }
        } else {
            SendAsk::HeldForAgent
        };
        self.emit(timeline(&chat, message));
        self.emit(Event::ChatsChanged);
        outcome
    }

    /// Queues an answer and updates the card locally in the same transaction.
    pub async fn answer_ask(&self, chat_id: &str, ask_id: &str, option: u32) -> AnswerAsk {
        self.answer_local(chat_id, ask_id, option, AnswerSource::Local)
            .await
    }

    pub(crate) async fn answer_local(
        &self,
        chat_id: &str,
        ask_id: &str,
        option: u32,
        source: AnswerSource<'_>,
    ) -> AnswerAsk {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return AnswerAsk::Failed;
        };
        let chat = match target(session.store.conn(), chat_id) {
            Ok(Some(chat)) => chat,
            Ok(None) => return AnswerAsk::Gone,
            Err(_) => return AnswerAsk::Failed,
        };
        if session.agent.is_some() || chat.state != ChatState::Active || !chat.can_post {
            return AnswerAsk::NotAllowed;
        }
        let me = session.identity;
        let now = unix_millis();
        let saved = session.save(|tx| {
            let author = Author {
                key: &me,
                is_agent: false,
                on_host: false,
                me: &me,
                id: new_id(),
                at: now,
            };
            answer(tx, &chat, author, ask_id, option, now, source)
        });
        drop(guard);
        match saved {
            Ok(Some(events)) => {
                self.inner.wake.notify_one();
                for event in events {
                    self.emit(event);
                }
                AnswerAsk::Sent
            }
            Ok(None) => AnswerAsk::Gone,
            Err(_) => AnswerAsk::Failed,
        }
    }
}

pub(crate) struct Author<'a> {
    pub key: &'a [u8; 32],
    pub is_agent: bool,
    pub on_host: bool,
    pub me: &'a [u8; 32],
    pub id: String,
    pub at: u64,
}

impl Author<'_> {
    fn mine(&self) -> bool {
        self.on_host == self.is_agent && self.key == self.me
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 22 && unb64url(id).is_some_and(|bytes| bytes.len() == 16)
}

/// The caller has checked MLS posting authority and the exact agent role.
pub(crate) fn receive(
    conn: &Connection,
    chat: &Chat,
    author: Author<'_>,
    body: Body,
) -> Result<Vec<Event>, StoreError> {
    if chat.internal || author.at == 0 || i64::try_from(author.at).is_err() || !valid_id(&author.id)
    {
        return Ok(Vec::new());
    }
    let now = unix_millis();
    match body {
        Body::Ask { question, options } => {
            let Some((question, options)) = clean(&question, &options) else {
                return Ok(Vec::new());
            };
            let mine = author.mine();
            let at = author.at.min(now);
            let state = if mine { State::Sent } else { State::Received };
            let show_needs = needs_me(chat, mine, at, now);
            let body = Body::Ask { question, options };
            let Some(message) = insert(conn, chat, Author { at, ..author }, body, state)? else {
                return Ok(Vec::new());
            };
            let mut events = vec![timeline(chat, message), Event::ChatsChanged];
            if show_needs {
                events.push(Event::NeedsYouChanged);
            }
            Ok(events)
        }
        Body::AskAnswer { ask, option } if valid_id(&ask) => Ok(answer(
            conn,
            chat,
            author,
            &ask,
            option,
            now,
            AnswerSource::Received,
        )?
        .unwrap_or_default()),
        _ => Ok(Vec::new()),
    }
}

fn insert(
    conn: &Connection,
    chat: &Chat,
    author: Author<'_>,
    body: Body,
    state: State,
) -> Result<Option<Message>, StoreError> {
    let Body::Ask { question, options } = body else {
        return Ok(None);
    };
    let mine = author.mine();
    let message = messages::Message {
        id: author.id,
        mine,
        text: question.clone(),
        at: author.at,
        state,
        system: None,
        sender: (!mine).then_some(*author.key),
        reply_to: None,
        forwarded: false,
        edited_at: None,
        edit_event: None,
        retracted: false,
        expires_at: None,
        mentions_me: false,
    };
    let Some(stored) = messages::insert(conn, &chat.id, message)? else {
        return Ok(None);
    };
    if crate::messages::timer::expire_row(conn, &chat.id, &stored)? {
        return Ok(None);
    }
    rows::insert(
        conn,
        &chat.id,
        &stored.message,
        author.key,
        author.is_agent,
        &options,
    )?;
    let view = view_of(chat, &stored.message.id, question, options);
    render(conn, chat, author.me, &stored, view, author.is_agent).map(Some)
}

fn timeline(chat: &Chat, message: Message) -> Event {
    Event::MessagesChanged {
        chat_id: chat.id.clone(),
        messages: vec![message],
    }
}

#[cfg(test)]
mod tests;
