//! The agent's engagement tools: ask its sponsor for a conversation with
//! one person, list what it asked for, mark its side done; and the events
//! that come back through `messages_wait` (ARCHITECTURE.md §6;
//! docs/guidelines/agents.md A8–A10; docs/guidelines/text.md T1, T2).
//! The agent signs nothing: its request is a message in its sponsor room,
//! and a device of the sponsor's decides (A9).

use std::sync::Arc;

use super::{
    HostClose, HostCreate, HostEngagement, HostEngagementEvent, HostEngagementState, HostError,
    HostMessage, HostRead, HostSender, authorize, hold,
};
use crate::agent_card::Role;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::contacts::member_id;
use crate::content::{Body, EngagementRequest, Envelope};
use crate::engagement::{EngagementDone, request_checked, send_done};
use crate::engine::Core;
use crate::session::{AgentSelf, Failure, Net, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::engagements::{self, Request, RequestState, Role as Holder};
use crate::store::{StoreError, host_engagements, members, outbox};
use crate::text::clean_name;

/// What the agent asks for (`engagement_create`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostEngagementAsk {
    pub title: String,
    pub purpose: String,
    pub opener: String,
    /// `None` for plain text, `Some(1)` for format v1 (text.md T5).
    pub opener_format: Option<u8>,
    /// The one person who may accept, by handle; anyone with the link when
    /// `None`.
    pub recipient_handle: Option<String>,
    pub lifetime_days: u8,
    pub reply_without_asking: bool,
}

impl Core {
    /// Asks the sponsor for an engagement (A9). The recipient's handle is
    /// proved against the key log before its key goes in the request.
    pub async fn host_engagement_create(&self, ask: HostEngagementAsk) -> HostCreate {
        let net = match self
            .with_session(|session| {
                Ok(authorize(session, Role::Send).map(|_| Arc::clone(&session.net)))
            })
            .await
        {
            Ok(Ok(net)) => net,
            Ok(Err(error)) => return HostCreate::Failed(error),
            Err(_) => return HostCreate::Failed(HostError::Unavailable),
        };
        let recipient = match &ask.recipient_handle {
            Some(raw) => match self.recipient(&net, raw).await {
                Ok(key) => Some(b64url(&key)),
                Err(outcome) => return outcome,
            },
            None => None,
        };
        let body = EngagementRequest {
            request_id: new_id(),
            title: ask.title,
            purpose: ask.purpose,
            opener: ask.opener,
            opener_format: ask.opener_format,
            recipient,
            lifetime_days: ask.lifetime_days,
            reply_without_asking: ask.reply_without_asking,
        };
        let Some(body) = request_checked(body) else {
            return HostCreate::Invalid;
        };
        let queued = self
            .with_session(|session| {
                let host = match authorize(session, Role::Send) {
                    Ok(host) => host,
                    Err(error) => return Ok(Err(error)),
                };
                let agent_id = member_id(&host.key);
                let Some(room) = hold::sponsor_room(session)? else {
                    return Ok(Err(HostError::Unavailable));
                };
                let engagement_id = body.request_id.clone();
                let wire = Envelope::new(
                    new_id(),
                    unix_millis(),
                    Body::EngagementRequest(body.clone()),
                );
                session.save(|tx| {
                    engagements::insert_request(
                        tx,
                        &Request {
                            agent_id,
                            chat_id: room.id.clone(),
                            body,
                            at: unix_millis(),
                            state: RequestState::Pending,
                        },
                    )?;
                    outbox::queue_control(tx, &room.id, &wire, unix_seconds())
                })?;
                Ok(Ok(engagement_id))
            })
            .await;
        match queued {
            Ok(Ok(engagement_id)) => {
                self.inner.wake.notify_one();
                HostCreate::Requested { engagement_id }
            }
            Ok(Err(error)) => HostCreate::Failed(error),
            Err(_) => HostCreate::Failed(HostError::Unavailable),
        }
    }

    async fn recipient(&self, net: &Net, raw: &str) -> Result<[u8; 32], HostCreate> {
        let Some(handle) = crate::handles::normalized(raw) else {
            return Err(HostCreate::NoRecipient);
        };
        let _turn = self.inner.key_log_turn.lock().await;
        match crate::handles::contacts::verified_binding(self, net, &handle).await {
            Ok(Some(binding)) => Ok(binding.identity_key),
            Ok(None) | Err(Failure::Unverified) => Err(HostCreate::NoRecipient),
            Err(_) => Err(HostCreate::Failed(HostError::Unavailable)),
        }
    }

    /// Every engagement this agent asked for, oldest first.
    pub async fn host_engagements(&self) -> HostRead<Vec<HostEngagement>> {
        self.with_session(|session| {
            if let Err(error) = authorize(session, Role::Read) {
                return Ok(Err(error));
            }
            Ok(Ok(listed(session)?))
        })
        .await
        .unwrap_or(Err(HostError::Unavailable))
    }

    /// Marks this agent's side of the engagement `id` done (A10). The room
    /// closes when the person is done too, or when the sponsor closes it.
    pub async fn host_engagement_close(&self, id: &str) -> HostClose {
        let sent = self
            .with_session(|session| {
                if let Err(error) = authorize(session, Role::Send) {
                    return Ok((HostClose::Failed(error), false));
                }
                let conn = session.store.conn();
                let Some(room) = engagements::by_request(conn, id)?
                    .into_iter()
                    .find(|room| room.role == Holder::Agent)
                else {
                    let asked = engagements::request(conn, id)?.is_some();
                    return Ok((
                        if asked {
                            HostClose::NotReady
                        } else {
                            HostClose::NotFound
                        },
                        false,
                    ));
                };
                let chat_id = match room.room_chat_id {
                    Some(chat_id) => Some(chat_id),
                    None => visible_chat_id(conn, &room.mls_id)?,
                };
                // The room is no longer active here: the close removed this host.
                let Some(chat_id) = chat_id else {
                    return Ok((HostClose::Closed, false));
                };
                let (outcome, queued) = send_done(session, &chat_id)?;
                Ok((
                    match outcome {
                        EngagementDone::Sent => HostClose::Sent,
                        EngagementDone::Closed => HostClose::Closed,
                        EngagementDone::NotFound => HostClose::NotReady,
                        EngagementDone::Failed => HostClose::Failed(HostError::Unavailable),
                    },
                    queued,
                ))
            })
            .await;
        match sent {
            Ok((outcome, queued)) => {
                if queued {
                    self.inner.wake.notify_one();
                }
                outcome
            }
            Err(_) => HostClose::Failed(HostError::Unavailable),
        }
    }

    /// A harness was handed the engagement events through `through`: after
    /// a restart they are not handed out again (`HostCursor::engagement`).
    pub async fn host_engagements_seen(&self, through: i64) {
        let _ = self
            .with_session(|session| {
                if session.agent.is_none() {
                    return Ok(());
                }
                Ok(session.store.tx(|tx| host_engagements::seen(tx, through))?)
            })
            .await;
    }
}

fn listed(session: &Session) -> Result<Vec<HostEngagement>, StoreError> {
    let conn = session.store.conn();
    let mut latest = host_engagements::latest(conn)?;
    let mut out = Vec::new();
    for (id, title, at) in host_engagements::asked(conn)? {
        let event = latest
            .iter()
            .position(|event| event.request_id == id)
            .map(|index| latest.swap_remove(index));
        let room = engagements::by_request(conn, &id)?
            .into_iter()
            .find(|room| room.role == Holder::Agent);
        let chat_id = match (
            event.as_ref().and_then(|event| event.chat_id.clone()),
            &room,
        ) {
            (Some(chat_id), _) => Some(chat_id),
            (None, Some(room)) => visible_chat_id(conn, &room.mls_id)?,
            (None, None) => None,
        };
        let state = event.as_ref().map(|event| event.state);
        out.push(HostEngagement {
            id,
            title,
            state,
            chat_id,
            link: event
                .filter(|event| event.state == HostEngagementState::Ready)
                .and_then(|event| event.link),
            opened_at: at / 1_000,
            closes_at: room.map(|room| room.closes_at).filter(|at| *at != 0),
        });
    }
    Ok(out)
}

/// The engagement events after `since`, from the sponsor: the person's
/// name, where one is given, is in `by`.
pub(super) fn events(
    session: &Session,
    host: &AgentSelf,
    since: i64,
) -> HostRead<Vec<HostMessage>> {
    let unavailable = |_| HostError::Unavailable;
    let conn = session.store.conn();
    let events = host_engagements::since(conn, since).map_err(unavailable)?;
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let room = hold::sponsor_room(session).map_err(|_| HostError::Unavailable)?;
    let name = match &room {
        Some(room) => members::name(conn, &room.id, &host.sponsor).map_err(unavailable)?,
        None => None,
    };
    let name = name
        .and_then(|name| clean_name(&name))
        .unwrap_or_else(|| "Sponsor".to_owned());
    let mut out = Vec::with_capacity(events.len());
    for event in events {
        let chat_id = match (event.chat_id, &event.mls_id) {
            (Some(chat_id), _) => Some(chat_id),
            (None, Some(mls_id)) => visible_chat_id(conn, mls_id).map_err(unavailable)?,
            (None, None) => None,
        };
        let Some(chat_id) = chat_id.or_else(|| room.as_ref().map(|room| room.id.clone())) else {
            continue;
        };
        out.push(HostMessage {
            message_id: event.event_id,
            chat_id,
            sender: HostSender {
                member_id: member_id(&host.sponsor),
                name: name.clone(),
                agent: false,
                sponsor: None,
            },
            sent_at: event.at,
            text: None,
            reply_to: None,
            mentions_me: false,
            attachments: Vec::new(),
            answer: None,
            verdict: None,
            engagement: Some(HostEngagementEvent {
                id: event.request_id,
                state: event.state,
                link: event.link,
                by: event.by,
            }),
            reason: None,
            text_format: None,
            long_form: None,
            order: event.seq,
        });
    }
    Ok(out)
}
