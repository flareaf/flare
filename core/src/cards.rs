//! Self-issued contact cards (wireframe 9.1, Q15; docs/guidelines/keys.md K3;
//! docs/guidelines/envelopes.md E2–E4; docs/guidelines/text.md T1).

use std::sync::Arc;

use rusqlite::Connection;
use serde::Serialize;

use crate::clock::{format_rfc3339, unix_millis, unix_seconds};
use crate::codec::new_id;
use crate::contacts::{delete_token, post_once};
use crate::content::{Body, Envelope};
use crate::engine::Core;
use crate::invites::{Start, token_at_home};
use crate::messages::{render_one, timer};
use crate::net::NetError;
use crate::outcome::{Accept, Event, Message};
use crate::session::{Failure, Net, Session};
use crate::store::chats::{self, Chat};
use crate::store::messages::{self, State, Stored};
use crate::store::{StoreError, account, cards as rows, outbox};
use crate::text::clean_name;
use crate::tokens::ContactToken;

const CARD_LIFETIME_SECS: u64 = 30 * 86_400;
const MINT_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardView {
    pub name: String,
    pub can_start: bool,
    /// This device's choice for the card's note; the name, availability
    /// and Message action always show (docs/guidelines/app.md F3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<crate::outcome::CardDetail>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "The one queued card is returned by value without allocating a second message."
)]
pub enum SendCard {
    Queued { message: Message },
    Unreachable,
    RateLimited,
    NotFound,
    NotAllowed,
    Failed,
}

impl Core {
    /// Offers only the current device's account, never a contact selected by the caller.
    pub async fn send_my_card(&self, chat_id: &str) -> SendCard {
        match self.try_send_my_card(chat_id).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => SendCard::Unreachable,
            Err(Failure::Net(e)) if e.status() == Some(429) => SendCard::RateLimited,
            Err(Failure::Policy) => SendCard::NotAllowed,
            Err(_) => SendCard::Failed,
        }
    }

    async fn try_send_my_card(&self, chat_id: &str) -> Result<SendCard, Failure> {
        let _turn = self.inner.invite_turn.lock().await;
        let Some((net, host)) = self
            .with_session(|session| {
                if card_target(session, &session.net, chat_id)?.is_none() {
                    return Ok(None);
                }
                Ok(Some((
                    Arc::clone(&session.net),
                    session.account()?.cell_host,
                )))
            })
            .await?
        else {
            return Ok(SendCard::NotFound);
        };
        let expires_at = unix_seconds() + CARD_LIFETIME_SECS;
        let token = mint(&net, &host, expires_at).await?;
        let saved = self
            .with_session(|session| queue(session, &net, chat_id, &token, expires_at))
            .await;
        let message = match saved {
            Ok(Some(message)) => message,
            failed => {
                // Registration succeeded but no SQLCipher outbox entry owns it.
                let _ = delete_token(&net, &token.selector).await;
                return failed.map(|_| SendCard::NotFound);
            }
        };
        self.inner.wake.notify_one();
        self.emit(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![message.clone()],
        });
        self.emit(Event::ChatsChanged);
        Ok(SendCard::Queued { message })
    }

    /// Spend the token only for the identity of the authenticated card author.
    pub async fn accept_card(&self, chat_id: &str, message_id: &str) -> Accept {
        match self.try_accept_card(chat_id, message_id).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => Accept::Unreachable,
            Err(Failure::Net(e)) if e.is(401, "contact_token") => Accept::Spent,
            Err(Failure::Net(e)) if e.status() == Some(429) => Accept::RateLimited,
            Err(_) => Accept::Failed,
        }
    }

    async fn try_accept_card(&self, chat_id: &str, message_id: &str) -> Result<Accept, Failure> {
        let target = self
            .with_session(|session| card_claim(session, chat_id, message_id))
            .await?;
        let Some(Claim {
            token,
            name,
            issuer,
        }) = target
        else {
            return Ok(Accept::Invalid);
        };
        self.start_chat(&token, Some(&name), Start::Card(issuer))
            .await
    }

    /// Reset every still-live selector this store minted, even for deleted chats.
    /// A network failure leaves the not-yet-confirmed selectors available to retry.
    pub(crate) async fn revoke_minted(&self, net: &Net) -> Result<(), Failure> {
        let selectors = self
            .with_session(|session| {
                if session.agent.is_some() || !session.owns_active_net(net) {
                    return Err(Failure::State);
                }
                session.save(|tx| rows::minted_live(tx, unix_seconds()))
            })
            .await?;
        for selector in selectors {
            delete_token(net, &selector).await?;
            self.with_session(|session| {
                if !session.owns_active_net(net) {
                    return Err(Failure::State);
                }
                session.save(|tx| rows::minted_remove(tx, &selector))
            })
            .await?;
        }
        Ok(())
    }
}

fn card_target(session: &Session, net: &Net, chat_id: &str) -> Result<Option<Chat>, Failure> {
    if session.agent.is_some() || !session.owns_active_net(net) || !net.registered() {
        return Err(Failure::State);
    }
    let conn = session.store.conn();
    let chat = chats::target_by_id(conn, chat_id)?.filter(|chat| chat.group_id.is_some());
    if let Some(chat) = &chat
        && !crate::media::send::can_post(conn, chat)?
    {
        return Err(Failure::Policy);
    }
    Ok(chat)
}

async fn mint(net: &Net, host: &str, expires_at: u64) -> Result<ContactToken, Failure> {
    for _ in 0..MINT_ATTEMPTS {
        let token = ContactToken::generate(host);
        let expiry = format_rfc3339(expires_at).ok_or(Failure::State)?;
        match post_once(net, &token, expiry).await {
            Ok(()) => return Ok(token),
            Err(Failure::Net(e)) if e.is(409, "selector_taken") => continue,
            Err(failure) => return Err(failure),
        }
    }
    Err(Failure::State)
}

fn queue(
    session: &mut Session,
    net: &Net,
    chat_id: &str,
    token: &ContactToken,
    expires_at: u64,
) -> Result<Option<Message>, Failure> {
    let Some(chat) = card_target(session, net, chat_id)? else {
        return Ok(None);
    };
    let name =
        clean_name(&account::display_name(session.store.conn())?.name).ok_or(Failure::State)?;
    let me = session.identity;
    let at = unix_millis();
    let wire = Envelope::new(
        new_id(),
        at,
        Body::ContactCard {
            name: name.clone(),
            contact_token: Some(token.text()),
        },
    );
    let plaintext = wire.to_bytes().map_err(|_| Failure::Store)?;
    session.save(|tx| {
        let mut stored = insert_message(tx, &chat, wire.id, name, at, None, State::Sending)?
            .ok_or(StoreError::Db)?;
        stored.has_card = true;
        let id = &stored.message.id;
        rows::minted_insert(tx, &token.selector, chat_id, expires_at)?;
        rows::insert(tx, chat_id, id, &stored.message.text, None)?;
        outbox::queue_message(tx, chat_id, Some(id), &plaintext, unix_seconds())?;
        render_one(tx, &chat, &me, &stored).map(Some)
    })
}

struct Claim {
    token: ContactToken,
    name: String,
    issuer: [u8; 32],
}

fn card_claim(
    session: &Session,
    chat_id: &str,
    message_id: &str,
) -> Result<Option<Claim>, Failure> {
    if session.agent.is_some() {
        return Err(Failure::Policy);
    }
    let conn = session.store.conn();
    let Some(card) = rows::get(conn, chat_id, message_id, unix_millis())? else {
        return Ok(None);
    };
    let (Some(token), Some(issuer)) = (
        card.token.as_deref().and_then(ContactToken::parse),
        card.issuer,
    ) else {
        return Ok(None);
    };
    if !token_at_home(&session.account()?, &token)
        || crate::store::contacts::requests::reject(conn, &issuer)?
    {
        return Ok(None);
    }
    Ok(Some(Claim {
        token,
        name: card.name,
        issuer,
    }))
}

pub(crate) struct Incoming {
    /// Account identity from the authenticated device credential, not its leaf key.
    pub sender: [u8; 32],
    pub id: String,
    pub at: u64,
    pub name: String,
    pub contact_token: Option<String>,
}

/// The application dispatcher has already checked the device and post authority.
pub(crate) fn receive(
    session: &mut Session,
    chat: Chat,
    seq: u64,
    incoming: Incoming,
) -> Result<Vec<Event>, Failure> {
    let me = session.me();
    let mine = me == incoming.sender;
    let token = if !mine
        && session.agent.is_none()
        && let Some(text) = incoming.contact_token.as_deref()
        && let Some(parsed) = ContactToken::parse(text)
        && token_at_home(&session.account()?, &parsed)
    {
        Some(text)
    } else {
        None
    };
    let saved = session.save(|tx| {
        account::set_since(tx, seq)?;
        let Some(name) = clean_name(&incoming.name) else {
            return Ok(None);
        };
        let Some(mut stored) = insert_message(
            tx,
            &chat,
            incoming.id,
            name,
            incoming.at.min(unix_millis()),
            (!mine).then_some(incoming.sender),
            if mine { State::Sent } else { State::Received },
        )?
        else {
            return Ok(None);
        };
        if timer::expire_row(tx, &chat.id, &stored)? || stored.message.retracted {
            return Ok(None);
        }
        rows::insert(
            tx,
            &chat.id,
            &stored.message.id,
            &stored.message.text,
            token,
        )?;
        stored.has_card = true;
        render_one(tx, &chat, &me, &stored).map(Some)
    })?;
    Ok(saved.map_or_else(Vec::new, |message| {
        vec![
            Event::MessagesChanged {
                chat_id: chat.id,
                messages: vec![message],
            },
            Event::ChatsChanged,
        ]
    }))
}

fn insert_message(
    conn: &Connection,
    chat: &Chat,
    id: String,
    name: String,
    at: u64,
    sender: Option<[u8; 32]>,
    state: State,
) -> Result<Option<Stored>, StoreError> {
    messages::insert(
        conn,
        &chat.id,
        messages::Message {
            id,
            mine: sender.is_none(),
            text: name,
            at,
            state,
            system: None,
            sender,
            reply_to: None,
            forwarded: false,
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
    )
}

mod compact;
#[cfg(test)]
mod tests;
