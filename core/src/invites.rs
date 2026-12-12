//! Meeting someone: the person's own invite (wireframe 3.1), naming a
//! scanned or pasted code before anything happens (3.2, 3.3), and starting
//! a chat from someone's invite: claim their devices' key packages with the
//! token, check every leaf, make the group at epoch 0, register its
//! delivery group, and add them in one commit and one Welcome
//! (ARCHITECTURE.md D4, D12; docs/guidelines/keys.md K2, K3, K11;
//! docs/guidelines/envelopes.md E3–E5; spec use case 1).

mod authority;
pub(crate) use authority::Start;

use openmls::prelude::KeyPackage;
use qrcode::{Color, QrCode};
use reqwest::Method;
use serde::Deserialize;
use zeroize::Zeroizing;

use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{new_id, random, unb64url};
use crate::contacts::{delete_token, post_many};
use crate::engine::{Core, Loaded};
use crate::groups::create;
use crate::invite::{self, Code};
use crate::mls::MlsError;
use crate::net::NetError;
use crate::outcome::{Accept, CodeKind, Event, Invite, InviteResult, Qr};
use crate::session::{Failure, Net};
use crate::store::account::{self, InviteRow};
use crate::store::chats::{self, NewChat};
use crate::store::outbox;
use crate::sync::commit::{self, BuildIntent, CommitIntent};
use crate::tokens::{ContactToken, delivery_token_hash, key_package_ref};

#[derive(Deserialize)]
struct Claimed {
    identity_key: String,
    key_packages: Vec<String>,
}

struct PeerPackages {
    identity: [u8; 32],
    adds: Vec<(KeyPackage, String)>,
}

/// The code drawn as one SVG path: a `h`/`v` run per row of dark modules.
pub fn qr(link: &str) -> Option<Qr> {
    let code = QrCode::new(link.as_bytes()).ok()?;
    let size = code.width();
    let colors = code.to_colors();
    let mut path = String::new();
    for y in 0..size {
        let mut x = 0;
        while x < size {
            if colors.get(y * size + x) == Some(&Color::Dark) {
                let start = x;
                while x < size && colors.get(y * size + x) == Some(&Color::Dark) {
                    x += 1;
                }
                path.push_str(&format!("M{start} {y}h{}v1h-{}z", x - start, x - start));
            } else {
                x += 1;
            }
        }
    }
    Some(Qr {
        size: u32::try_from(size).ok()?,
        path,
    })
}

fn invite_failure(failure: Failure) -> InviteResult {
    match failure {
        Failure::Net(NetError::Unreachable) => InviteResult::Unreachable,
        Failure::Net(e) if e.status() == Some(429) => InviteResult::RateLimited,
        _ => InviteResult::Failed,
    }
}

impl Core {
    /// The person's invite, registering a token on first use; `reset`
    /// ends the old one first, so every link made from it stops working.
    pub async fn invite(&self, reset: bool) -> InviteResult {
        match self.try_invite(reset).await {
            Ok(result) => result,
            Err(failure) => invite_failure(failure),
        }
    }

    async fn try_invite(&self, reset: bool) -> Result<InviteResult, Failure> {
        let _turn = self.inner.invite_turn.lock().await;
        let (net, account, held) = {
            let (guard, loaded) = self.session().await;
            let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
                return Err(Failure::State);
            };
            let account = session.account()?;
            let held = account::invite_get(session.store.conn())?;
            (std::sync::Arc::clone(&session.net), account, held)
        };
        let server = account.server.clone().ok_or(Failure::State)?;
        if reset {
            self.revoke_minted(&net).await?;
        }
        if let Some(held) = &held {
            if held.registered && !reset {
                return link_result(&server, &account.name, held);
            }
            // Ended before a new one is made; an unknown selector answers
            // the same, so this is safe to repeat.
            delete_token(&net, &held.selector).await?;
        }
        for _ in 0..2 {
            let token = ContactToken::generate(&account.cell_host);
            let row = InviteRow {
                selector: token.selector.clone(),
                host: token.host.clone(),
                secret: token.secret.clone(),
                registered: false,
            };
            self.with_session(|session| session.save(|tx| account::invite_put(tx, &row)))
                .await?;
            match post_many(&net, &token).await {
                Ok(_) => {
                    let row = InviteRow {
                        registered: true,
                        ..row
                    };
                    self.with_session(|session| session.save(|tx| account::invite_put(tx, &row)))
                        .await?;
                    return link_result(&server, &account.name, &row);
                }
                // A selector already taken: a fresh one.
                Err(Failure::Net(e)) if e.is(409, "selector_taken") => continue,
                Err(failure) => return Err(failure),
            }
        }
        Ok(InviteResult::Failed)
    }

    /// Names a code before anything happens (D12).
    pub async fn inspect(&self, text: &str) -> CodeKind {
        match invite::read(text) {
            Code::DeviceLink => CodeKind::DeviceLink,
            Code::Engagement { .. } => CodeKind::Engagement,
            Code::Unknown => CodeKind::Unknown,
            Code::Contact { token, name } => {
                if self.is_own(&token).await {
                    CodeKind::Own
                } else {
                    CodeKind::Contact { name }
                }
            }
        }
    }

    async fn is_own(&self, token: &ContactToken) -> bool {
        let (guard, _) = self.session().await;
        guard
            .as_ref()
            .and_then(|session| account::invite_get(session.store.conn()).ok().flatten())
            .is_some_and(|held| held.selector == token.selector && held.host == token.host)
    }

    /// Starts a chat from someone's invite (wireframe 3.3, "Message …").
    pub async fn accept(&self, text: &str) -> Accept {
        match self.try_accept(text).await {
            Ok(accept) => accept,
            Err(Failure::Net(NetError::Unreachable)) => Accept::Unreachable,
            Err(Failure::Net(e)) if e.is(401, "contact_token") => Accept::Spent,
            Err(Failure::Net(e)) if e.status() == Some(429) => Accept::RateLimited,
            Err(_) => Accept::Failed,
        }
    }

    async fn try_accept(&self, text: &str) -> Result<Accept, Failure> {
        let Code::Contact { token, name } = invite::read(text) else {
            return Ok(Accept::Invalid);
        };
        if self.is_own(&token).await {
            return Ok(Accept::Own);
        }
        self.start_chat(&token, name.as_deref(), Start::Invite)
            .await
    }

    pub(crate) async fn start_chat(
        &self,
        token: &ContactToken,
        name: Option<&str>,
        source: Start<'_>,
    ) -> Result<Accept, Failure> {
        let expected = source.expected();
        let request = source.request();
        let (net, account) = {
            let (guard, loaded) = self.session().await;
            let (Loaded::Ready, Some(session)) = (loaded, guard.as_ref()) else {
                return Err(Failure::State);
            };
            if !session.net.registered() {
                return Err(Failure::State);
            }
            if let Some(identity) = expected
                && crate::store::contacts::requests::reject(session.store.conn(), identity)?
            {
                return Ok(Accept::Invalid);
            }
            (std::sync::Arc::clone(&session.net), session.account()?)
        };
        // Only this server's cells: federation with others is not open.
        if !token_at_home(&account, token) {
            return Ok(Accept::Invalid);
        }
        let PeerPackages { identity, adds } = match self.claim_peer(&net, token, expected).await? {
            Ok(peer) => peer,
            Err(outcome) => {
                if let (Accept::Existing { chat_id }, Some(request)) = (&outcome, request) {
                    self.accept_existing_request(&net, request, chat_id).await?;
                }
                return Ok(outcome);
            }
        };
        let member_ref = key_package_ref(&random::<32>(), &account.cell_host);
        let (chat_id, token0, mls_group_id) = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                if expected.is_some()
                    && crate::store::contacts::requests::reject(session.store.conn(), &identity)?
                {
                    return Err(Failure::Policy);
                }
                let group = session.mls.create_group(None, &member_ref)?;
                let token0 = session.mls.token(&group)?;
                let mls_group_id = group.group_id().as_slice().to_vec();
                let chat_id = new_id();
                session.save(|tx| {
                    chats::insert(
                        tx,
                        &NewChat {
                            id: &chat_id,
                            mls_group_id: &mls_group_id,
                            group_id: None,
                            peer_identity: Some(&identity),
                            name_from_invite: name,
                            kind: crate::outcome::ChatKind::Person,
                        },
                        unix_millis(),
                    )
                })?;
                Ok((chat_id, token0, mls_group_id))
            })
            .await?;
        let group_id = match create::register(
            &net,
            &create::creation_key(),
            &member_ref,
            &delivery_token_hash(&token0),
        )
        .await
        {
            Ok(id) => id,
            Err(failure) => {
                let _ = self
                    .with_session(|session| session.save(|tx| chats::delete(tx, &chat_id)))
                    .await;
                return Err(failure);
            }
        };

        let requests_changed = self
            .with_session(|session| {
                if !session.owns_active_net(&net) {
                    return Err(Failure::State);
                }
                let mut mls_group = session
                    .mls
                    .load_group(&mls_group_id)?
                    .ok_or(Failure::State)?;
                let built = commit::build(session, &mut mls_group, BuildIntent::Create(adds))?
                    .ok_or(Failure::State)?;
                let session_identity = session.identity;
                session.save(|tx| {
                    chats::set_group(tx, &chat_id, &group_id)?;
                    chats::supersede(tx, &identity, &chat_id)?;
                    outbox::queue_commit(
                        tx,
                        &chat_id,
                        &built,
                        &CommitIntent::Create,
                        unix_seconds(),
                    )?;
                    crate::messages::timer::apply_default(tx, &chat_id, &session_identity)?;
                    crate::requests::connected(
                        tx,
                        &identity,
                        &chat_id,
                        request.map(|request| request.handle.as_str()),
                    )
                })
            })
            .await?;
        self.wake_own_admission_for_chat();
        if requests_changed {
            self.emit(Event::RequestsChanged);
        }
        self.emit(Event::ChatsChanged);
        // Queue reach behind the Welcome, then send both on this outbox turn.
        // An interrupted registration retries on its own schedule.
        self.register_reach().await;
        let _ = self.flush().await;
        self.inner.reach_wake.notify_one();
        self.inner.wake.notify_one();
        Ok(Accept::Started { chat_id })
    }

    async fn claim_peer(
        &self,
        net: &Net,
        token: &ContactToken,
        expected: Option<&[u8; 32]>,
    ) -> Result<Result<PeerPackages, Accept>, Failure> {
        let bearer = Zeroizing::new(token.text());
        // The cell hands out the oldest ordinary package first, at most 29
        // old ones per device before a current package or refreshed resort.
        for _ in 0..30 {
            let claimed: Claimed = net
                .bearer(Method::POST, "/v1/key-packages/claim", &bearer, None, &[])
                .await?
                .json()?;
            let identity: [u8; 32] = unb64url(&claimed.identity_key)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or(Failure::Net(NetError::Unexpected))?;
            if expected.is_some_and(|expected| *expected != identity) {
                return Ok(Err(Accept::Invalid));
            }
            let found = self
                .with_session(|session| {
                    if !session.owns_active_net(net) {
                        return Err(Failure::State);
                    }
                    if identity == session.identity {
                        return Ok(Some(Err(Accept::Own)));
                    }
                    if let Some(chat) = chats::by_peer(session.store.conn(), &identity)? {
                        return Ok(Some(Err(Accept::Existing { chat_id: chat.id })));
                    }
                    let mut adds = Vec::new();
                    let mut oldest_only = !claimed.key_packages.is_empty();
                    for value in &claimed.key_packages {
                        let Some(bytes) = unb64url(value) else {
                            oldest_only = false;
                            continue;
                        };
                        match session.mls.claimed_person_package(&bytes, &identity) {
                            Ok(package) => {
                                adds.push((package, key_package_ref(&bytes, &token.host)))
                            }
                            Err(MlsError::Outdated) => (),
                            Err(_) => oldest_only = false,
                        }
                    }
                    if !adds.is_empty() {
                        return Ok(Some(Ok(PeerPackages { identity, adds })));
                    }
                    if oldest_only && expected.is_none() {
                        return Ok(None);
                    }
                    Err(Failure::Mls)
                })
                .await?;
            if let Some(found) = found {
                return Ok(found);
            }
        }
        Err(Failure::Mls)
    }
}

pub(crate) fn token_at_home(account: &account::Account, token: &ContactToken) -> bool {
    account.cells.contains(&token.host)
        || account.cells.is_empty() && token.host == account.cell_host
}

fn link_result(server: &str, name: &str, held: &InviteRow) -> Result<InviteResult, Failure> {
    let token = ContactToken {
        selector: held.selector.clone(),
        host: held.host.clone(),
        secret: held.secret.clone(),
    };
    let link = invite::link(server, &token, name);
    let qr = qr(&link).ok_or(Failure::State)?;
    Ok(InviteResult::Ok {
        invite: Invite {
            link,
            name: name.to_owned(),
            qr,
        },
    })
}
