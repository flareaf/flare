//! Requests by handle (ARCHITECTURE.md D4, D11, §7; delivery.md D10;
//! envelopes.md E3). One padded token, no text and no response on Ignore.

mod wire;

use reqwest::Method;
use rusqlite::Transaction;
use serde::Serialize;

use crate::clock::{format_rfc3339, unix_millis, unix_seconds};
use crate::codec::{b64url, new_id};
use crate::handles::{contacts::verified_binding, normalized};
use crate::invites::Start;
use crate::net::{Body, NetError, mailbox::Item};
use crate::outcome::{
    Accept, AskHandle, BlockedList, ContactChange, Event, RequestAction, Requests,
};
use crate::session::{Failure, Session};
use crate::store::{StoreError, account, chats, contacts, keylog, requests as store};
use crate::tokens::ContactToken;
use crate::{Core, member_id};

#[derive(Serialize)]
struct Request<'a> {
    handle: &'a str,
    sealed: String,
}

impl Core {
    pub async fn ask_handle(&self, raw: &str) -> AskHandle {
        let Some(handle) = normalized(raw) else {
            return AskHandle::Invalid;
        };
        match self.try_ask_handle(&handle).await {
            Ok(outcome) => outcome,
            Err(Failure::Unverified) => AskHandle::Unverified,
            Err(Failure::Net(NetError::Unreachable)) => AskHandle::Unreachable,
            Err(Failure::Net(error)) if error.status() == Some(429) => AskHandle::RateLimited,
            Err(_) => AskHandle::Failed,
        }
    }

    async fn try_ask_handle(&self, handle: &str) -> Result<AskHandle, Failure> {
        let _turn = self.inner.key_log_turn.lock().await;
        let net = self.directory_net().await?;
        let (me, mine) = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                Ok((
                    session.identity,
                    keylog::active_handle(session.store.conn())?,
                ))
            })
            .await?;
        let Some(mine) = mine else {
            return Ok(AskHandle::NoHandle);
        };
        if mine == handle {
            return Ok(AskHandle::OwnHandle);
        }
        let Some(peer) = verified_binding(self, &net, handle).await? else {
            return Ok(AskHandle::NotFound);
        };
        if peer.identity_key == me {
            return Ok(AskHandle::OwnHandle);
        }
        let token = ContactToken::generate(&net.client.cell().host);
        let sealed = wire::seal_request(&peer.identity_key, &me, &mine, &token)
            .ok_or(Failure::Unverified)?;
        let at = unix_seconds();
        let expiry =
            format_rfc3339(at.saturating_add(store::ASK_LIFETIME)).ok_or(Failure::State)?;
        crate::contacts::post_once(&net, &token, expiry).await?;
        self.with_session(|session| {
            if !session.owns_active_net(&net) {
                return Err(Failure::State);
            }
            session.save(|tx| {
                store::asks_expire(tx, at)?;
                store::ask_put(tx, &peer.identity_key, handle, &token.selector, at)
            })
        })
        .await?;
        let request = Request {
            handle,
            sealed: b64url(&sealed),
        };
        let status = net
            .signed(
                Method::POST,
                "/v1/requests",
                Some(Body::json(&request)?),
                &[],
            )
            .await?
            .status;
        if status != 202 {
            return Err(NetError::Unexpected.into());
        }
        Ok(AskHandle::Sent)
    }

    pub(crate) async fn accept_existing_request(
        &self,
        net: &crate::session::Net,
        request: &store::RequestRow,
        chat_id: &str,
    ) -> Result<(), Failure> {
        let changed = self
            .with_session(|session| {
                if !session.owns_active_net(net) {
                    return Err(Failure::State);
                }
                session.save(|tx| connected(tx, &request.identity, chat_id, Some(&request.handle)))
            })
            .await?;
        if changed {
            self.emit(Event::RequestsChanged);
        }
        self.inner.wake.notify_one();
        self.emit(Event::ChatsChanged);
        Ok(())
    }

    pub async fn requests(&self) -> Requests {
        self.with_session(|session| {
            session.request_key.as_ref().ok_or(Failure::Policy)?;
            Ok(Requests::Ok {
                requests: store::list(session.store.conn())?,
            })
        })
        .await
        .unwrap_or(Requests::Failed)
    }

    pub async fn blocked(&self) -> BlockedList {
        self.with_session(|session| {
            session.request_key.as_ref().ok_or(Failure::Policy)?;
            Ok(BlockedList::Ok {
                entries: contacts::requests::blocked(session.store.conn())?,
            })
        })
        .await
        .unwrap_or(BlockedList::Failed)
    }

    pub async fn ignore_request(&self, id: &str) -> RequestAction {
        match self.delete_request(id).await {
            Ok(true) => RequestAction::Done,
            Ok(false) => RequestAction::NotFound,
            Err(_) => RequestAction::Failed,
        }
    }

    pub async fn accept_request(&self, id: &str) -> RequestAction {
        match self.try_accept_request(id).await {
            Ok(outcome) => outcome,
            Err(Failure::Net(NetError::Unreachable)) => RequestAction::Unreachable,
            Err(Failure::Net(error)) if error.status() == Some(429) => RequestAction::RateLimited,
            Err(_) => RequestAction::Failed,
        }
    }

    async fn try_accept_request(&self, id: &str) -> Result<RequestAction, Failure> {
        let Some(request) = self
            .with_session(|session| {
                session.request_key.as_ref().ok_or(Failure::Policy)?;
                Ok(store::get(session.store.conn(), id)?)
            })
            .await?
        else {
            return Ok(RequestAction::NotFound);
        };
        let token = ContactToken::parse(&request.token).ok_or(Failure::Store)?;
        let name = format!("@{}", request.handle);
        match self
            .start_chat(&token, Some(&name), Start::Request(&request))
            .await
        {
            Ok(Accept::Started { chat_id }) => Ok(RequestAction::Started { chat_id }),
            Ok(Accept::Existing { chat_id }) => Ok(RequestAction::Existing { chat_id }),
            Ok(Accept::Invalid | Accept::Own) => {
                self.delete_request(id).await?;
                Ok(RequestAction::Spent)
            }
            Err(Failure::Net(error)) if error.is(401, "contact_token") => {
                self.delete_request(id).await?;
                Ok(RequestAction::Spent)
            }
            Err(error) => Err(error),
            _ => Ok(RequestAction::Failed),
        }
    }

    pub async fn block_request(&self, id: &str) -> RequestAction {
        let contact = self
            .with_session(|session| {
                session.request_key.as_ref().ok_or(Failure::Policy)?;
                session.save(|tx| {
                    let Some(request) = store::get(tx, id)? else {
                        return Ok(None);
                    };
                    contacts::requests::prepare_block(
                        tx,
                        &request.identity,
                        &request.handle,
                        unix_millis(),
                    )?;
                    Ok(Some(member_id(&request.identity)))
                })
            })
            .await;
        let contact = match contact {
            Ok(Some(contact)) => contact,
            Ok(None) => return RequestAction::NotFound,
            Err(_) => return RequestAction::Failed,
        };
        match self.block_contact(&contact).await {
            ContactChange::Done => RequestAction::Done,
            ContactChange::NotFound => RequestAction::NotFound,
            ContactChange::Unreachable => RequestAction::Unreachable,
            ContactChange::RateLimited => RequestAction::RateLimited,
            ContactChange::Failed => RequestAction::Failed,
        }
    }

    async fn delete_request(&self, id: &str) -> Result<bool, Failure> {
        let removed = self
            .with_session(|session| {
                session.request_key.as_ref().ok_or(Failure::Policy)?;
                session.save(|tx| store::delete(tx, id))
            })
            .await?;
        if removed {
            self.emit(Event::RequestsChanged);
        }
        Ok(removed)
    }
}

pub(crate) fn received(session: &mut Session, item: &Item) -> Result<Vec<Event>, Failure> {
    let Some(opened) = session
        .request_key
        .as_ref()
        .filter(|_| item.group_id.is_none())
        .and_then(|scalar| wire::open_request(scalar, &item.bytes))
    else {
        return crate::receive::pass(session, item.seq);
    };
    let me = session.identity;
    let account = session.account()?;
    if opened.identity == me || !crate::invites::token_at_home(&account, &opened.token) {
        return crate::receive::pass(session, item.seq);
    }
    session.save(|tx| {
        account::set_since(tx, item.seq)?;
        if contacts::requests::reject(tx, &opened.identity)?
            || chats::by_peer(tx, &opened.identity)?.is_some()
        {
            return Ok(Vec::new());
        }
        let changed = store::put(
            tx,
            &store::RequestRow {
                id: new_id(),
                identity: opened.identity,
                handle: opened.handle,
                token: opened.token.text(),
                at: unix_seconds(),
            },
        )?;
        Ok(changed
            .then_some(Event::RequestsChanged)
            .into_iter()
            .collect())
    })
}

/// Called by the transaction that records a newly usable direct chat. A
/// confirmed peer and its presentation appear together, even before reach.
pub(crate) fn connected(
    tx: &Transaction<'_>,
    peer: &[u8; 32],
    chat_id: &str,
    hint: Option<&str>,
) -> Result<bool, StoreError> {
    contacts::set_chat(tx, peer, chat_id)?;
    if let Some(hint) = hint {
        contacts::requests::hint(tx, peer, hint)?;
    }
    crate::own::contact_changed(tx, peer)?;
    store::delete_by_identity(tx, peer)
}
