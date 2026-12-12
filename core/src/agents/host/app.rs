//! The sponsored HTTP app's consent and connected state use its exact private
//! agent room (ARCHITECTURE.md §6; agents.md A1, A4; envelopes.md E2, E4).

use reqwest::Url;
use rusqlite::Connection;

use super::{HostError, HostSend, authenticated, hold, send};
use crate::agent_card::AgentCard;
use crate::agents::{held, oauth::OAuthError, wire::utc_timestamp};
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::content::{AppReport, AppStatus, Body, Envelope};
use crate::engine::{Core, Loaded};
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::{StoreError, agents, asks, chats::Chat, oauth, outbox};

const CHOICES: [&str; 2] = ["Allow", "Refuse"];

fn signed_url(card: &AgentCard) -> Option<Url> {
    Url::parse(card.ai.proven_url.as_deref()?).ok()
}

fn request_question(card: &AgentCard) -> Option<String> {
    let url = signed_url(card)?;
    Some(format!(
        "{} wants to sign in to {} again.",
        url.host_str()?,
        card.shown_label()
    ))
}

pub(crate) fn matches_sign_in(card: &AgentCard, body: &Body) -> bool {
    matches!(body, Body::Ask { question, options }
        if options == &CHOICES && request_question(card).is_some_and(|fixed| fixed == *question))
}

/// These envelopes contain no caller-controlled send, and only the signed app
/// of this exact room can use the reauthorization and status exception.
pub(super) fn private_app_control(card: &AgentCard, body: &Body) -> bool {
    match body {
        Body::AgentStatus {
            working: false,
            app: AppReport::Connected(report),
        } => signed_url(card).is_some_and(|url| url.host_str() == Some(report.client.as_str())),
        Body::AgentStatus {
            working: false,
            app: AppReport::SignedOut,
        } => signed_url(card).is_some(),
        other => matches_sign_in(card, other),
    }
}

impl Core {
    pub fn host_oauth_loopback_cell(&self) -> bool {
        crate::net::app_metadata::local_cell(&self.inner.settings.cell)
    }

    pub async fn host_oauth_identity(&self) -> Result<Option<String>, OAuthError> {
        let (guard, loaded) = self.session().await;
        match loaded {
            Loaded::None => Ok(None),
            Loaded::Ready => guard
                .as_ref()
                .and_then(|session| session.agent.as_ref())
                .and_then(|host| host.card.ai.proven_url.clone())
                .map(Some)
                .ok_or(OAuthError::InvalidGrant),
            _ => Err(OAuthError::Unavailable),
        }
    }

    pub async fn host_oauth_room_ready(&self) -> bool {
        self.with_session(|session| {
            Ok(authenticated(session).is_ok() && hold::sponsor_room(session)?.is_some())
        })
        .await
        .unwrap_or(false)
    }

    pub async fn host_oauth_live_families(
        &self,
        resource: &str,
    ) -> Result<std::collections::HashSet<String>, OAuthError> {
        self.with_session(|session| {
            let host = authenticated(session).map_err(|_| Failure::Policy)?;
            Ok(oauth::live_families(
                session.store.conn(),
                oauth::Audience {
                    agent_id: &host.id,
                    resource,
                },
            )?)
        })
        .await
        .map_err(to_oauth)
    }

    /// Fixed words, choices and audience. No MCP argument can turn this
    /// restricted private approval into an arbitrary ask.
    pub async fn host_oauth_ask(&self, client_id: &str) -> Result<String, OAuthError> {
        let (seq, id) = self
            .with_session(|session| {
                let host = authenticated(session).map_err(|_| Failure::Policy)?;
                checked_client(&host.card, client_id)?;
                let private = hold::sponsor_room(session)?.ok_or(Failure::State)?;
                let question = request_question(&host.card).ok_or(Failure::Policy)?;
                let me = session.me();
                let options = CHOICES.into_iter().map(str::to_owned).collect();
                let id = new_id();
                let wire =
                    Envelope::new(id.clone(), unix_millis(), Body::Ask { question, options });
                let bytes = wire.to_bytes().map_err(|_| Failure::State)?;
                let seq = session.save(|tx| send::enqueue(tx, &private, &me, wire, &bytes))?;
                Ok((seq, id))
            })
            .await
            .map_err(to_oauth)?;
        match self
            .await_entry(seq, HostSend::Sent { message_id: id })
            .await
        {
            HostSend::Sent { message_id } => Ok(message_id),
            HostSend::Failed(HostError::Ended(_)) => Err(OAuthError::Ended),
            HostSend::Refused => Err(OAuthError::InvalidGrant),
            _ => Err(OAuthError::Unavailable),
        }
    }

    pub async fn host_oauth_answer(&self, ask_id: &str) -> Result<Option<bool>, OAuthError> {
        self.with_session(|session| {
            let host = authenticated(session).map_err(|_| Failure::Policy)?;
            let private = hold::sponsor_room(session)?.ok_or(Failure::State)?;
            let conn = session.store.conn();
            let Some(ask) = asks::get(conn, &private.id, ask_id)? else {
                return Err(Failure::Policy);
            };
            if ask.asker != host.key
                || !ask.from_agent
                || ask.options != CHOICES
                || request_question(&host.card).is_none_or(|question| question != ask.question)
            {
                return Err(Failure::Policy);
            }
            Ok(
                asks::prior(conn, &private.id, ask_id, &host.sponsor, false)?
                    .filter(|answer| answer.sent_at >= ask.at)
                    .map(|answer| answer.option == 0),
            )
        })
        .await
        .map_err(to_oauth)
    }

    pub async fn host_oauth_used(&self, client_id: &str, force: bool) -> Result<(), OAuthError> {
        let queued = self
            .with_session(|session| {
                let host = authenticated(session).map_err(|_| Failure::Policy)?;
                let url = checked_client(&host.card, client_id)?;
                let client = url.host_str().ok_or(Failure::Policy)?;
                let private = hold::sponsor_room(session)?.ok_or(Failure::State)?;
                let at = unix_seconds();
                let last_used = utc_timestamp(at).ok_or(Failure::State)?;
                session.save(|tx| {
                    if !oauth::has_live_client(tx, client_id, at)?
                        || !oauth::record_usage(tx, client, at, force)?
                    {
                        return Ok(false);
                    }
                    queue_status(
                        tx,
                        &private,
                        AppReport::Connected(AppStatus {
                            client: client.to_owned(),
                            last_used,
                        }),
                    )?;
                    Ok(true)
                })
            })
            .await
            .map_err(to_oauth)?;
        if queued {
            self.inner.wake.notify_one();
        }
        Ok(())
    }

    /// Queue the sponsor's command. The app line changes only on the host's
    /// authenticated confirmation, not on this local enqueue.
    pub async fn sign_out_app(&self, agent_id: &str) -> bool {
        let queued = self
            .with_session(|session| {
                if session.agent.is_some() {
                    return Ok(false);
                }
                let conn = session.store.conn();
                let Some(agent) = agents::by_id(conn, agent_id)? else {
                    return Ok(false);
                };
                let Some(private) = agent.chat_id.as_deref() else {
                    return Ok(false);
                };
                let Some(chat) = crate::store::chats::by_id(conn, private)? else {
                    return Ok(false);
                };
                let Some(group) = session.mls.load_group(&chat.mls_group_id)? else {
                    return Ok(false);
                };
                let Some((bound, card)) = held::own_agent(conn, &chat, &group, &session.identity)?
                else {
                    return Ok(false);
                };
                if bound.id != agent_id || signed_url(&card).is_none() {
                    return Ok(false);
                }
                let at = unix_millis();
                session.save(|tx| {
                    outbox::queue_control(
                        tx,
                        private,
                        &Envelope::new(new_id(), at, Body::AppSignOut {}),
                        at / 1_000,
                    )
                })?;
                Ok(true)
            })
            .await
            .unwrap_or(false);
        if queued {
            self.inner.wake.notify_one();
        }
        queued
    }
}

fn checked_client(card: &AgentCard, client_id: &str) -> Result<Url, Failure> {
    let signed = signed_url(card).ok_or(Failure::Policy)?;
    let client = Url::parse(client_id).map_err(|_| Failure::Policy)?;
    if client.origin() != signed.origin() {
        return Err(Failure::Policy);
    }
    Ok(client)
}

fn to_oauth(error: Failure) -> OAuthError {
    match error {
        Failure::Policy => OAuthError::InvalidGrant,
        Failure::State => OAuthError::Unavailable,
        _ => OAuthError::Failed,
    }
}

pub(super) fn sign_out(
    session: &mut Session,
    private: &Chat,
    seq: u64,
) -> Result<Vec<Event>, Failure> {
    session.save(|tx| {
        crate::store::account::set_since(tx, seq)?;
        oauth::clear(tx)?;
        queue_status(tx, private, AppReport::SignedOut)?;
        Ok(vec![Event::AgentsChanged])
    })
}

fn queue_status(conn: &Connection, chat: &Chat, app: AppReport) -> Result<(), StoreError> {
    let at = unix_millis();
    outbox::queue_control(
        conn,
        &chat.id,
        &Envelope::new(
            new_id(),
            at,
            Body::AgentStatus {
                working: false,
                app,
            },
        ),
        at / 1_000,
    )
}
