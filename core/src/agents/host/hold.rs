//! Hold approval is enforced by the host, inside the exact authenticated
//! sponsor room (ARCHITECTURE.md §6; agents.md A1, A4; envelopes.md E2, E4).

mod review;

pub(crate) use review::{settle, settle_entry};

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{HostError, files, is_sponsor_room, room_card, send};
use crate::agent_card::Role;
use crate::agents::outcome::AgentChatSetting;
use crate::agents::scope::Admit;
use crate::clock::{rfc3339, unix_millis};
use crate::codec::{b64url, new_id, unb64url};
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::outcome::{ChatKind, Event};
use crate::receive::Effects;
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat};
use crate::store::host_holds::Outcome;
use crate::store::{
    StoreError, account, host_activity, host_files, host_holds, host_settings, outbox,
};

pub(super) fn direct(session: &Session, chat: &Chat, now: u64) -> Result<bool, StoreError> {
    // The caller already proved the current MLS card and immutable private room.
    if chat.kind == ChatKind::Agent {
        return Ok(true);
    }
    let setting = host_settings::get(session.store.conn(), &chat.mls_group_id)?;
    Ok(host_settings::allows_direct(&setting, now))
}

pub(super) fn sponsor_room(session: &Session) -> Result<Option<Chat>, Failure> {
    let host = session.agent.as_ref().ok_or(Failure::State)?;
    Ok(chats::list(session.store.conn())?.into_iter().find(|chat| {
        chat.kind == ChatKind::Agent
            && host.can_list(chat)
            && room_card(session, chat, host).is_ok()
    }))
}

pub(super) fn stage(
    conn: &Connection,
    private: &Chat,
    target: &Chat,
    id: &str,
    view: serde_json::Value,
    packet: Option<&[u8]>,
    at: u64,
) -> Result<(), StoreError> {
    open(conn, private, target, id, packet)?;
    let seq = announce(conn, &private.id, &target.mls_group_id, id, view, at)?;
    host_holds::announced(conn, id, seq)
}

/// The hold exists before its sponsor hears of it: a held file is first
/// sent to them whole, and announced with that copy.
pub(super) fn open(
    conn: &Connection,
    private: &Chat,
    target: &Chat,
    id: &str,
    packet: Option<&[u8]>,
) -> Result<(), StoreError> {
    host_holds::insert(
        conn,
        host_holds::New {
            id,
            chat: &target.id,
            group: &target.mls_group_id,
            joined_after: host_activity::joined_after(conn, &target.id)?,
            private_chat: Some(&private.id),
            packet,
        },
    )
}

/// Queues the `HeldSend` control; its outbox entry, which a held file
/// waits on.
pub(super) fn announce(
    conn: &Connection,
    private: &str,
    target: &[u8],
    id: &str,
    view: serde_json::Value,
    at: u64,
) -> Result<i64, StoreError> {
    outbox::queue_control(
        conn,
        private,
        &Envelope::new(
            new_id(),
            at,
            Body::HeldSend {
                send_id: id.to_owned(),
                conversation: b64url(target),
                content: view,
            },
        ),
        at / 1_000,
    )?;
    Ok(conn.last_insert_rowid())
}

pub(crate) struct Control<'a> {
    pub seq: u64,
    pub sender: &'a [u8; 32],
    pub subject: &'a [u8; 32],
    pub kind: Kind,
    pub event_id: &'a str,
    pub at: u64,
}

pub(crate) fn receive(
    session: &mut Session,
    private: &Chat,
    group: &MlsGroup,
    from: Control<'_>,
    body: Body,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let Some(host) = session.agent.as_ref() else {
        return Err(Failure::State);
    };
    if from.kind != Kind::Device
        || from.sender != &host.sponsor
        || private.kind != ChatKind::Agent
        || !host.can_list(private)
        || !is_sponsor_room(group, host, Some(from.subject))?
    {
        session.save(|tx| account::set_since(tx, from.seq))?;
        return Ok(Vec::new());
    }
    match body {
        Body::AppSignOut {} if host.card.ai.proven_url.is_some() => {
            effects.queued = true;
            super::app::sign_out(session, private, from.seq)
        }
        Body::AgentSetting {
            conversation,
            send_without_asking,
            without_asking_until,
            mentions_only,
        } => {
            // The sponsor room, or a room the card or its grant admits (A8).
            let group = unb64url(&conversation)
                .filter(|group| *group == private.mls_group_id || host.admits(group) != Admit::No);
            let setting = AgentChatSetting {
                send_without_asking,
                // A malformed or negative expiry cannot grant indefinite sending.
                without_asking_until: without_asking_until
                    .as_deref()
                    .map(|at| rfc3339(at).unwrap_or(0)),
                mentions_only,
            };
            let changed = session.save(|tx| {
                account::set_since(tx, from.seq)?;
                match group {
                    Some(group) if i64::try_from(from.at).is_ok() => {
                        host_settings::put(tx, &group, &setting, from.at, from.event_id)
                    }
                    _ => Ok(false),
                }
            })?;
            Ok(if changed {
                vec![Event::ChatsChanged]
            } else {
                Vec::new()
            })
        }
        Body::SendVerdict { send_id, send } => {
            let decision = if send {
                prepare(session, &send_id)?
            } else {
                Decision::Decline
            };
            let me = session.me();
            session.save(|tx| {
                account::set_since(tx, from.seq)?;
                if !host_holds::witness(
                    tx,
                    &host_activity::Verdict {
                        chat_id: &private.id,
                        send_id: &send_id,
                        sent: send,
                        event_id: from.event_id,
                        // Device leaves authenticate the sponsor's account; that
                        // same account key is indexed in the local member roster.
                        sender: from.sender,
                        at: from.at.clamp(1, unix_millis()),
                    },
                )? {
                    return Ok(Vec::new());
                }
                match decision {
                    Decision::Decline => Ok(finish_event(settle(tx, &send_id, Outcome::Failed)?)
                        .into_iter()
                        .collect()),
                    Decision::Upload => {
                        files::release(tx, &send_id)?;
                        effects.host_files = true;
                        Ok(Vec::new())
                    }
                    Decision::Post(post) => {
                        let Post {
                            chat,
                            packet,
                            bytes,
                        } = *post;
                        let seq = send::enqueue(tx, &chat, &me, packet, &bytes)?;
                        host_holds::queued(tx, &send_id, seq)?;
                        effects.queued = true;
                        Ok(Vec::new())
                    }
                }
            })
        }
        _ => session.save(|tx| {
            account::set_since(tx, from.seq)?;
            Ok(Vec::new())
        }),
    }
}

enum Decision {
    Decline,
    Upload,
    Post(Box<Post>),
}

struct Post {
    chat: Chat,
    packet: Envelope,
    bytes: Vec<u8>,
}

fn prepare(session: &Session, id: &str) -> Result<Decision, Failure> {
    let conn = session.store.conn();
    let Some(held) =
        host_holds::get(conn, id)?.filter(|hold| hold.state == host_holds::State::Open)
    else {
        return Ok(Decision::Decline);
    };
    let host = session.agent.as_ref().ok_or(Failure::State)?;
    let packet = held
        .packet
        .as_deref()
        .map(Envelope::from_bytes)
        .transpose()
        .map_err(|_| Failure::Store)?;
    let role = if let Some(packet) = &packet {
        if packet.id != id || !matches!(packet.body, Body::Text { .. } | Body::Ask { .. }) {
            return Err(Failure::Store);
        }
        send::role(&packet.body).ok_or(Failure::Store)?
    } else {
        Role::SendFiles
    };
    let chat = match send::authorized_target(session, host, &held.chat, role) {
        Ok(chat) => chat,
        Err(HostError::Unavailable) => return Err(Failure::Store),
        Err(_) => return Ok(Decision::Decline),
    };
    if chat.mls_group_id != held.group
        || chat.kind == ChatKind::Agent
        || host_activity::joined_after(conn, &chat.id)? != held.joined_after
    {
        return Ok(Decision::Decline);
    }
    match packet.zip(held.packet) {
        Some((packet, bytes)) if send::target_is_present(conn, &chat, &packet.body)? => {
            Ok(Decision::Post(Box::new(Post {
                chat,
                packet,
                bytes,
            })))
        }
        Some(_) => Ok(Decision::Decline),
        // A file that answers a message gone or due since it was held starts
        // no upload, as a held text with such a reply is declined.
        None => {
            let reply = host_files::payload(conn, id)?.and_then(|payload| payload.reply_to);
            match reply {
                Some(target) if !send::reply_live(conn, &chat.id, &target)? => {
                    Ok(Decision::Decline)
                }
                _ => Ok(Decision::Upload),
            }
        }
    }
}

/// Recheck live room authority when an accepted intent actually reaches
/// the outbox turn, including when it resumes after a restart or race.
pub(crate) fn can_transmit(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    clear: &[u8],
) -> Result<bool, Failure> {
    let host = session.agent.as_ref().ok_or(Failure::State)?;
    let card = match super::room_card_in_group(group, host) {
        Ok(card) => card,
        Err(HostError::Unavailable) => return Err(Failure::Store),
        Err(_) => return Ok(false),
    };
    let wire = Envelope::from_bytes(clear).map_err(|_| Failure::State)?;
    // The agent's own Done is a lifecycle signal (A10), not a send: no role
    // gates it, only that this admitted leaf is genuinely in the room.
    if matches!(wire.body, Body::EngagementDone {}) {
        return Ok(chat.kind == ChatKind::Group);
    }
    // A9: the request is the agent's only part, and only to its sponsor.
    let request = matches!(wire.body, Body::EngagementRequest(_)) && card.allows(Role::Send);
    if matches!(wire.body, Body::HeldSend { .. })
        || request
        || chat.kind == ChatKind::Agent && super::app::private_app_control(&card, &wire.body)
    {
        return Ok(chat.kind == ChatKind::Agent && is_sponsor_room(group, host, None)?);
    }
    Ok(send::role(&wire.body).is_some_and(|role| host.card.allows(role) && card.allows(role)))
}

pub(crate) fn finish_event(chat: Option<String>) -> Option<Event> {
    chat.map(|chat_id| Event::MessagesChanged {
        chat_id,
        messages: Vec::new(),
    })
}

pub(crate) fn removed(
    conn: &Connection,
    chat: &str,
    events: &mut Vec<Event>,
) -> Result<(), StoreError> {
    for id in host_holds::affected(conn, chat)? {
        events.extend(finish_event(settle(conn, &id, Outcome::Failed)?));
    }
    Ok(())
}

/// Every live send is settled, then nothing of them is kept.
pub(super) fn revoke(conn: &Connection) -> Result<(), StoreError> {
    for id in host_holds::live(conn)? {
        settle(conn, &id, Outcome::Failed)?;
    }
    host_files::revoke(conn)?;
    host_holds::revoke(conn)?;
    crate::store::oauth::clear(conn)
}
