//! Chats as a person uses them: the list, one chat's messages a page at a
//! time or a bounded window (window.rs), reading, sending and trying again
//! (wireframes 2.1, 2.2, 2.4; ARCHITECTURE.md §1, D10; docs/guidelines/app.md F3, F6;
//! docs/guidelines/text.md T1, T2, T5). A message is stored and queued here and
//! encrypted when it is sent (sync.rs).

mod presentation;
mod window;

pub(crate) use presentation::composer;
pub(crate) use presentation::{
    message, message_for, names, page_messages, page_messages_at, summary, title,
};

use crate::clock::{unix_millis, unix_seconds};
use crate::engine::{Core, Loaded};
use crate::messages::{Draft, queue_person_text, receipts, render_one};
use crate::outcome::{Chats, Composer, Event, MarkRead, Message, Messages, Retry, Send};
use crate::session::Session;
use crate::store::attachments::outgoing;
use crate::store::chats;
use crate::store::messages::{self, Cursor, State};
use crate::store::{outbox, reads};
use crate::text::format::TextFormat;
use crate::text::{MAX_TEXT_BYTES, clean_text};

/// Messages in a page when the caller does not say.
pub const PAGE: u32 = 50;
/// The most messages one page holds.
pub const MAX_PAGE: u32 = 200;

impl Core {
    pub async fn chats(&self) -> Chats {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Chats::Failed;
        };
        let listed = chats::list(session.store.conn()).ok().and_then(|chats| {
            chats
                .iter()
                .filter(|chat| {
                    session
                        .agent
                        .as_ref()
                        .is_none_or(|host| host.can_list(chat))
                })
                .map(|chat| summary(session, chat))
                .collect::<Result<Vec<_>, _>>()
                .ok()
        });
        listed.map_or(Chats::Failed, |chats| Chats::Ok { chats })
    }

    /// One chat and a page of its messages in the order they arrived on this
    /// device (mine when queued, theirs when stored): the newest
    /// `limit` (`PAGE` when absent, at most `MAX_PAGE`), or those older than
    /// the message whose cursor is `before`. Reading marks nothing read.
    pub async fn messages(
        &self,
        chat_id: &str,
        before: Option<&str>,
        limit: Option<u32>,
    ) -> Messages {
        let before = match before.map(Cursor::parse) {
            None => None,
            Some(Some(cursor)) => Some(cursor),
            Some(None) => return Messages::Failed,
        };
        let limit = limit.unwrap_or(PAGE).clamp(1, MAX_PAGE);
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return Messages::Failed;
        };
        let chat = match chats::by_id(session.store.conn(), chat_id) {
            Ok(Some(chat)) if chat.group_id.is_some() => chat,
            Ok(_) => return Messages::NotFound,
            Err(_) => return Messages::Failed,
        };
        if session
            .agent
            .as_ref()
            .is_some_and(|host| !host.can_read(&chat))
        {
            return Messages::NotFound;
        }
        let Ok((page, more)) = messages::page(session.store.conn(), chat_id, before, limit) else {
            return Messages::Failed;
        };
        let Ok(names) = names(session.store.conn(), &chat) else {
            return Messages::Failed;
        };
        let projected = page_messages(session, &chat, &page, &names).and_then(|mut messages| {
            if session.agent.is_none() {
                receipts::state_of(
                    session.store.conn(),
                    &chat,
                    &session.identity,
                    &mut messages,
                )?;
            }
            Ok(messages)
        });
        match (summary(session, &chat), projected) {
            (Ok(chat), Ok(messages)) => Messages::Ok {
                chat,
                messages,
                more,
            },
            _ => Messages::Failed,
        }
    }

    /// Marks the chat read up to its newest message: the CLI's deliberate
    /// whole-chat read, on the same bounded path as `mark_seen`.
    pub async fn mark_read(&self, chat_id: &str) -> MarkRead {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return MarkRead::Failed;
        };
        let chat = match chats::by_id(session.store.conn(), chat_id) {
            Ok(Some(chat))
                if chat.group_id.is_some()
                    && session
                        .agent
                        .as_ref()
                        .is_none_or(|host| host.can_read(&chat)) =>
            {
                chat
            }
            Ok(_) => return MarkRead::NotFound,
            Err(_) => return MarkRead::Failed,
        };
        let human = session.agent.is_none();
        let now = unix_millis();
        let changed = session.save(|tx| match reads::newest(tx, chat_id, now)? {
            Some(ceiling) => window::read_through(tx, &chat, ceiling, now, human),
            None => Ok((false, false)),
        });
        drop(guard);
        self.settle_read(changed)
    }

    /// After a read commits: wake the outbox for a queued receipt or sync,
    /// and repaint the list when the unread count may have changed.
    fn settle_read(&self, changed: Result<(bool, bool), crate::session::Failure>) -> MarkRead {
        let Ok((moved, queued)) = changed else {
            return MarkRead::Failed;
        };
        if queued {
            self.inner.wake.notify_one();
        }
        if moved {
            self.emit(Event::ChatsChanged);
        }
        MarkRead::Ok
    }

    /// Whether anything for the chat still waits in the outbox, such as the
    /// commit and name that follow accepting an invite. A chat that cannot
    /// be read is not sending.
    pub async fn sending(&self, chat_id: &str) -> bool {
        let (guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
            return false;
        };
        chats::sending(session.store.conn(), chat_id).unwrap_or(false)
    }

    /// Stores a text and queues it; the outbox sends it (wireframe 2.4).
    pub async fn send(&self, chat_id: &str, draft: Draft) -> Send {
        self.send_formatted(chat_id, draft, None).await
    }

    /// [`Core::send`] in the grammar the person chose (text.md T5): the
    /// marker travels beside the source, which stays what every reader shows
    /// without it.
    pub async fn send_formatted(
        &self,
        chat_id: &str,
        draft: Draft,
        format: Option<TextFormat>,
    ) -> Send {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return Send::Failed;
        };
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(refused) => return refused.into(),
        };
        let text = match checked_text(&draft.text) {
            Ok(text) => text,
            Err(refused) => return refused.into(),
        };
        let me = session.identity;
        let saved = session.save(|tx| {
            let draft = Draft { text, ..draft };
            let stored = queue_person_text(tx, &chat, &me, draft, format, unix_millis())?;
            render_one(tx, &chat, &me, &stored)
        });
        drop(guard);
        let Ok(sent) = saved else {
            return Send::Failed;
        };
        self.queued_text(chat_id, &sent);
        Send::Queued { message: sent }
    }

    /// After a person's text is queued: its chat and the list repaint, then
    /// one wake of the outbox, so its Sending view never lands after the
    /// flusher's Sent one.
    pub(crate) fn queued_text(&self, chat_id: &str, message: &Message) {
        self.emit(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![message.clone()],
        });
        self.emit(Event::ChatsChanged);
        self.inner.wake.notify_one();
    }

    /// Sends a failed message again, encrypted afresh.
    pub async fn retry(&self, chat_id: &str, message_id: &str) -> Retry {
        let (mut guard, loaded) = self.session().await;
        let (Loaded::Ready, Some(session)) = (loaded, guard.as_mut()) else {
            return Retry::Failed;
        };
        let chat = match person_text_chat(session, chat_id) {
            Ok(chat) => chat,
            Err(Refusal::Removed) => return Retry::Removed,
            Err(Refusal::NotAllowed) => return Retry::NotAllowed,
            Err(Refusal::NotFound) => return Retry::NotFound,
            Err(Refusal::Empty | Refusal::TooLong | Refusal::Failed) => return Retry::Failed,
        };
        let mut stored = match messages::get(session.store.conn(), chat_id, message_id) {
            Ok(Some(stored)) if stored.message.mine => stored,
            Ok(_) => return Retry::NotFound,
            Err(_) => return Retry::Failed,
        };
        if stored.has_attachments {
            if stored.message.retracted
                || stored
                    .message
                    .expires_at
                    .is_some_and(|at| at <= unix_millis())
            {
                return Retry::NotFound;
            }
            if !self.media_known() {
                return Retry::NotAllowed;
            }
            match crate::media::send::can_post(session.store.conn(), &chat) {
                Ok(true) => {}
                Ok(false) => return Retry::NotAllowed,
                Err(_) => return Retry::Failed,
            }
        }
        let me = session.identity;
        if stored.message.state != State::Failed {
            return render_one(session.store.conn(), &chat, &me, &stored)
                .map_or(Retry::Failed, |message| Retry::Queued { message });
        }
        let Ok(entry) = outbox::for_message(session.store.conn(), chat_id, message_id) else {
            return Retry::Failed;
        };
        let upload = entry.is_none();
        if upload && !stored.has_attachments {
            return Retry::Failed;
        }
        let queued = session.save(|tx| {
            if let Some(entry) = entry {
                outbox::retry(tx, entry.seq, unix_seconds())?;
            } else if !outgoing::retry(tx, chat_id, message_id)? {
                return Err(crate::store::StoreError::Db);
            }
            messages::set_state(tx, chat_id, message_id, State::Sending)?;
            stored.message.state = State::Sending;
            render_one(tx, &chat, &me, &stored)
        });
        drop(guard);
        let Ok(queued) = queued else {
            return Retry::Failed;
        };
        self.emit(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![queued.clone()],
        });
        if upload {
            self.inner.media_wake.notify_one();
        } else {
            self.inner.wake.notify_one();
        }
        Retry::Queued { message: queued }
    }
}

/// Why a person's text is not queued, before any row is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotAllowed,
    NotFound,
    Removed,
    Empty,
    TooLong,
    Failed,
}

impl From<Refusal> for Send {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotAllowed => Send::NotAllowed,
            Refusal::NotFound => Send::NotFound,
            Refusal::Removed => Send::Removed,
            Refusal::Empty => Send::Empty,
            Refusal::TooLong => Send::TooLong,
            Refusal::Failed => Send::Failed,
        }
    }
}

/// The native gates every person's text passes, a send, a draft's commit
/// or a revised failed text alike (F3): never an agent's session, a chat
/// this person can open, a composer that takes text. A consent or
/// key-change hold still queues; the outbox keeps it until released.
pub(crate) fn person_text_chat(session: &Session, chat_id: &str) -> Result<chats::Chat, Refusal> {
    if session.agent.is_some() {
        return Err(Refusal::NotAllowed);
    }
    let chat = match chats::by_id(session.store.conn(), chat_id) {
        Ok(Some(chat)) if chat.group_id.is_some() => chat,
        Ok(_) => return Err(Refusal::NotFound),
        Err(_) => return Err(Refusal::Failed),
    };
    match crate::engagement::closed_in(session.store.conn(), &chat) {
        Ok(false) => {}
        Ok(true) => return Err(Refusal::NotAllowed),
        Err(_) => return Err(Refusal::Failed),
    }
    match composer(&chat) {
        Composer::Removed => Err(Refusal::Removed),
        Composer::Leaving | Composer::AdminsOnly | Composer::Closed => Err(Refusal::NotAllowed),
        Composer::Open | Composer::NeedsConsent { .. } | Composer::HeldForKeyChange { .. } => {
            Ok(chat)
        }
    }
}

/// A text as it is sent (T2): cleaned, not empty, within the limit, never cut.
pub(crate) fn checked_text(raw: &str) -> Result<String, Refusal> {
    let text = clean_text(raw);
    if text.is_empty() {
        return Err(Refusal::Empty);
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(Refusal::TooLong);
    }
    Ok(text)
}
