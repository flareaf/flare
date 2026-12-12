//! Exact host application packets and the sponsor approval route
//! (ARCHITECTURE.md §6; agents.md A1, A4; delivery.md D15–D17; text.md T5).

use rusqlite::Connection;

use super::super::{HostError, HostRead, HostSend, authorize, authorized_chat, hold, room_card};
use crate::agent_card::Role;
use crate::agents::asks;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{AppReport, Body, Envelope};
use crate::session::{AgentSelf, Failure, Session};
use crate::store::chats::Chat;
use crate::store::messages::{self, State};
use crate::store::{
    StoreError, asks as ask_rows, host_activity, host_holds, host_settings, outbox,
};
use crate::text::format::TextFormat;

pub(super) enum Work {
    Answer(HostSend),
    Await(i64, String),
}

pub(in crate::agents::host) fn target(session: &Session, id: &str, role: Role) -> HostRead<Chat> {
    authorized_target(session, authorize(session, role)?, id, role)
}

pub(in crate::agents::host) fn authorized_target(
    session: &Session,
    host: &AgentSelf,
    id: &str,
    role: Role,
) -> HostRead<Chat> {
    let chat = authorized_chat(session, id, host)?;
    if !host.card.allows(role) || !room_card(session, &chat, host)?.allows(role) {
        return Err(HostError::NotAllowed);
    }
    Ok(chat)
}

pub(crate) fn role(body: &Body) -> Option<Role> {
    match body {
        Body::Text { .. } | Body::AgentStatus { .. } => Some(Role::Send),
        Body::Ask { .. } => Some(Role::Ask),
        Body::Reaction { .. } => Some(Role::React),
        Body::Media(_) => Some(Role::SendFiles),
        _ => None,
    }
}

/// What a send asks beyond its body's role: a second role the live room
/// must grant (a document needs `send files` even as text), and the
/// consumer a held send's receipt belongs to.
#[derive(Default)]
pub(super) struct Route<'a> {
    pub(super) also: Option<Role>,
    pub(super) consumer: Option<&'a str>,
}

pub(super) fn plan(
    session: &mut Session,
    id: &str,
    role: Role,
    (body, format): (Body, Option<TextFormat>),
    route: &Route<'_>,
) -> Result<HostRead<Work>, Failure> {
    let chat = match target(session, id, role) {
        Ok(chat) => chat,
        Err(error) => return Ok(Err(error)),
    };
    if let Some(also) = route.also
        && let Err(error) = target(session, id, also)
    {
        return Ok(Err(error));
    }
    let refuse = Ok(Ok(Work::Answer(HostSend::Refused)));
    let Some(body) = valid_body(body) else {
        return refuse;
    };
    let conn = session.store.conn();
    if !target_is_present(conn, &chat, &body)? {
        return Ok(Err(HostError::NoSuchMessage));
    }
    let at = unix_millis();
    // Only a text carries a format; it is part of the exact packet a
    // sponsor approves, never a way around the hold.
    let format = format.filter(|_| matches!(body, Body::Text { .. }));
    let packet = Envelope::new(new_id(), at, body).with_format(format);
    let bytes = packet.to_bytes().map_err(|_| Failure::State)?;
    let me = session.me();
    if hold::direct(session, &chat, at / 1_000)? {
        let message_id = packet.id.clone();
        let seq = session.save(|tx| enqueue(tx, &chat, &me, packet, &bytes))?;
        return Ok(Ok(Work::Await(seq, message_id)));
    }
    if role == Role::React {
        return refuse;
    }
    let Some(private) = hold::sponsor_room(session)? else {
        return Ok(Err(HostError::Unavailable));
    };
    let is_ask = matches!(packet.body, Body::Ask { .. });
    let view = serde_json::to_value(packet.body).map_err(|_| Failure::State)?;
    session.save(|tx| {
        hold::stage(tx, &private, &chat, &packet.id, view, Some(&bytes), at)?;
        match route.consumer {
            Some(consumer) => host_holds::set_consumer(tx, &packet.id, consumer),
            None => Ok(()),
        }
    })?;
    let send_id = packet.id;
    Ok(Ok(Work::Answer(if is_ask {
        HostSend::HeldAsk {
            ask_id: send_id.clone(),
            send_id,
        }
    } else {
        HostSend::Held { send_id }
    })))
}

fn valid_body(body: Body) -> Option<Body> {
    match body {
        Body::Ask { question, options } => {
            let (question, options) = asks::clean(&question, &options)?;
            Some(Body::Ask { question, options })
        }
        Body::Text { body: ref text, .. } if !text.is_empty() => Some(body),
        Body::Reaction { ref emoji, .. } if crate::messages::valid_emoji(emoji) => Some(body),
        _ => None,
    }
}

pub(in crate::agents::host) fn target_is_present(
    conn: &Connection,
    chat: &Chat,
    body: &Body,
) -> Result<bool, StoreError> {
    let id = match body {
        Body::Text { reply_to, .. } => {
            return reply_to.as_deref().map_or(Ok(true), |id| {
                super::files_api::reply_live(conn, &chat.id, id)
            });
        }
        Body::Reaction { target, .. } => Some(target.as_str()),
        _ => None,
    };
    id.map_or(Ok(true), |id| {
        host_activity::message_visible(conn, &chat.id, id)
    })
}

pub(super) fn status(
    session: &mut Session,
    id: &str,
    working: bool,
) -> Result<HostRead<Option<i64>>, Failure> {
    let chat = match target(session, id, Role::Send) {
        Ok(chat) => chat,
        Err(error) => return Ok(Err(error)),
    };
    let now = unix_millis();
    let seq = session.save(|tx| {
        if !host_settings::claim_status(tx, &chat.id, now / 1_000)? {
            return Ok(None);
        }
        outbox::queue_control(
            tx,
            &chat.id,
            &Envelope::new(
                new_id(),
                now,
                Body::AgentStatus {
                    working,
                    app: AppReport::Unchanged,
                },
            ),
            now / 1_000,
        )?;
        Ok(Some(tx.last_insert_rowid()))
    })?;
    Ok(Ok(seq))
}

pub(in crate::agents::host) fn enqueue(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    packet: Envelope,
    bytes: &[u8],
) -> Result<i64, StoreError> {
    let at = packet.sent_at;
    let format = packet.text_format;
    let visible = match packet.body {
        Body::Text {
            body,
            reply_to,
            forwarded,
            ..
        } => {
            let id = &packet.id;
            insert(conn, &chat.id, id, body, format, at, reply_to, forwarded)?;
            true
        }
        Body::Ask { question, options } => {
            let stored = insert(conn, &chat.id, &packet.id, question, None, at, None, false)?;
            ask_rows::insert(conn, &chat.id, &stored.message, me, true, &options)?;
            true
        }
        Body::Media(media) => {
            crate::media::receive::store(
                conn,
                chat,
                crate::media::receive::Author {
                    id: packet.id.clone(),
                    sender: me,
                    state: State::Sending,
                    at,
                    text_format: format,
                },
                media,
            )?
            .ok_or(StoreError::Db)?;
            true
        }
        Body::Reaction { .. } => false,
        _ => return Err(StoreError::Db),
    };
    outbox::queue_message(
        conn,
        &chat.id,
        visible.then_some(packet.id.as_str()),
        bytes,
        unix_seconds(),
    )?;
    Ok(conn.last_insert_rowid())
}

/// The host's own echo of a text or ask, its format marker stored with the
/// source exactly as the packet carries it.
#[allow(
    clippy::too_many_arguments,
    reason = "One echo row is written from the fields of one exact packet."
)]
fn insert(
    conn: &Connection,
    chat: &str,
    id: &str,
    text: String,
    text_format: Option<u8>,
    at: u64,
    reply_to: Option<String>,
    forwarded: bool,
) -> Result<messages::Stored, StoreError> {
    messages::insert_text(
        conn,
        chat,
        messages::Message {
            id: id.to_owned(),
            mine: true,
            text,
            at,
            state: State::Sending,
            system: None,
            sender: None,
            reply_to: reply_to.filter(|id| crate::history::valid_message_id(id)),
            forwarded,
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
        text_format,
    )?
    .ok_or(StoreError::Db)
}
