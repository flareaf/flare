//! Accepting an engagement link by external commit, and declining it
//! (docs/guidelines/agents.md A8; docs/guidelines/envelopes.md E7–E9;
//! docs/guidelines/keys.md K13; docs/guidelines/delivery.md D15). Accept
//! needs an account and no device of the sponsor's online: the bundle is
//! enough to build the commit, whose authenticated data is the link's
//! secret, and the cell takes it at the bundle's epoch or answers stale, in
//! which case the bundle is read again and the commit built again. Accept is
//! also the person's consent to the room's agent (Q31). Decline needs no
//! account.

use super::EngagementToken;
use super::outcome::{AcceptEngagement, DeclineEngagement, OpenerText};
use super::preview::{Opened, Refused, checked};
use crate::agents::conversation_consent::AllowOnJoin;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{b64url, new_id, random};
use crate::device_book::evidence;
use crate::engine::Core;
use crate::groups::apply;
use crate::invite::{self, Code};
use crate::net::NetError;
use crate::net::engagements::{self as cell, Join, Joined};
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Net, Session};
use crate::store::agent_activity::visible_chat_id;
use crate::store::engagements::{self, Held, Role};
use crate::store::messages::{AgentLine, System};
use crate::store::{StoreError, chats, members, messages, outbox};
use crate::tokens::{delivery_token_hash, key_package_ref};

/// Stale epochs in a row before Accept gives up: each is a commit the room
/// made between this device's read of the bundle and its join.
const ATTEMPTS: usize = 3;

enum Prepared {
    /// This device is already in the room.
    Member(String),
    /// A hidden chat over the joined group, and the join to send.
    Built(String, Join),
}

impl Core {
    /// Joins the room behind an `/e` link as this account (A8). Without an
    /// account it answers `NoAccount` and changes nothing.
    pub async fn accept_engagement(&self, code: &str) -> AcceptEngagement {
        let Code::Engagement { token, key } = invite::read(code) else {
            return AcceptEngagement::Invalid;
        };
        accepted(self.take_seat(&token, &key, None).await)
    }

    /// As `accept_engagement`, its first attempt built from `sealed`: a
    /// bundle read before the room moved on.
    #[cfg(test)]
    pub(crate) async fn accept_engagement_from(
        &self,
        code: &str,
        sealed: Vec<u8>,
    ) -> AcceptEngagement {
        let Code::Engagement { token, key } = invite::read(code) else {
            return AcceptEngagement::Invalid;
        };
        accepted(self.take_seat(&token, &key, Some(sealed)).await)
    }

    /// Declines the seat behind an `/e` link; the room hears it from the
    /// cell. Needs no account.
    pub async fn decline_engagement(&self, code: &str) -> DeclineEngagement {
        let Code::Engagement { token, .. } = invite::read(code) else {
            return DeclineEngagement::Invalid;
        };
        let holder = self.holder().await;
        let declined = match self.bearer_client(holder.as_ref()) {
            Ok(client) => cell::decline(&client, &token).await,
            Err(failure) => Err(failure),
        };
        match declined {
            Ok(true) => DeclineEngagement::Declined,
            Ok(false) => DeclineEngagement::Gone,
            Err(Failure::Net(NetError::Unreachable)) => DeclineEngagement::Unreachable,
            Err(_) => DeclineEngagement::Failed,
        }
    }

    async fn take_seat(
        &self,
        token: &EngagementToken,
        key: &[u8; 32],
        mut first: Option<Vec<u8>>,
    ) -> Result<AcceptEngagement, Failure> {
        let Some(holder) = self.holder().await else {
            return Ok(AcceptEngagement::NoAccount);
        };
        let net = &holder.net;
        for _ in 0..ATTEMPTS {
            let sealed = match first.take() {
                Some(sealed) => sealed,
                None => match cell::fetch(&net.client, token).await? {
                    Some(sealed) => sealed.bundle,
                    None => return Ok(AcceptEngagement::Gone),
                },
            };
            let opened = match checked(token, key, &sealed, unix_seconds()) {
                Ok(opened) => opened,
                Err(Refused::Gone) => return Ok(AcceptEngagement::Gone),
                Err(Refused::Invalid) => return Ok(AcceptEngagement::Invalid),
            };
            if opened.recipient.is_some_and(|key| key != holder.identity) {
                return Ok(AcceptEngagement::NotForYou);
            }
            let (chat_id, join) = match self
                .with_session(|session| prepare(session, net, token, &opened))
                .await?
            {
                Prepared::Member(chat_id) => return Ok(AcceptEngagement::Joined { chat_id }),
                Prepared::Built(chat_id, join) => (chat_id, join),
            };
            let group_id = match cell::join(net, token, &join).await {
                Ok(Joined::Member { group_id, .. }) => group_id,
                Ok(Joined::Stale) => {
                    self.discard_unregistered(net, &chat_id).await?;
                    continue;
                }
                refused => {
                    self.discard_unregistered(net, &chat_id).await?;
                    return match refused {
                        Err(Failure::Net(error)) if error.is(403, "not_recipient") => {
                            Ok(AcceptEngagement::NotForYou)
                        }
                        Err(failure) => Err(failure),
                        Ok(_) => Ok(AcceptEngagement::Gone),
                    };
                }
            };
            let events = self
                .with_session(|session| keep(session, (&chat_id, &group_id), token, key, &opened))
                .await?;
            for event in events {
                self.emit(event);
            }
            self.inner.wake.notify_one();
            self.check_sponsor(net, &chat_id, &opened).await;
            return Ok(AcceptEngagement::Joined { chat_id });
        }
        Ok(AcceptEngagement::Failed)
    }

    /// The lander's key-log check once more, now the room is joined (E8): a
    /// fresh sponsor's leaf may have settled since the link opened. A proof
    /// that does not check, or no answer, leaves the sponsor unverified.
    async fn check_sponsor(&self, net: &Net, chat_id: &str, opened: &Opened) {
        let checks = crate::handles::account::verified(self, net, opened.sponsor).await;
        if !checks.unwrap_or(false) {
            return;
        }
        let proved = self
            .with_session(|session| {
                session.save(|tx| engagements::sponsor_proved(tx, &opened.room.id))
            })
            .await;
        if proved.unwrap_or(false) {
            self.emit(Event::MembersChanged {
                chat_id: chat_id.to_owned(),
            });
        }
    }
}

fn accepted(result: Result<AcceptEngagement, Failure>) -> AcceptEngagement {
    match result {
        Ok(outcome) => outcome,
        Err(Failure::Net(NetError::Unreachable)) => AcceptEngagement::Unreachable,
        Err(_) => AcceptEngagement::Failed,
    }
}

/// The external commit, merged into a group saved under a hidden chat until
/// the cell takes it (as a new room waits for its registration).
fn prepare(
    session: &mut Session,
    net: &Net,
    token: &EngagementToken,
    opened: &Opened,
) -> Result<Prepared, Failure> {
    if !session.owns_active_net(net) {
        return Err(Failure::State);
    }
    if let Some(chat_id) = visible_chat_id(session.store.conn(), &opened.room.id)? {
        return Ok(Prepared::Member(chat_id));
    }
    let account = session.account()?;
    let member_ref = key_package_ref(&random::<32>(), &account.cell_host);
    let built = (|| {
        let bundle = &opened.bundle;
        let (group, commit) =
            session
                .mls
                .external_join(&bundle.group_info, &bundle.tree, &token.secret)?;
        let token_hash = delivery_token_hash(&session.mls.token(&group)?);
        let chat_id = new_id();
        session.save(|tx| {
            chats::insert(
                tx,
                &chats::NewChat {
                    id: &chat_id,
                    group_id: None,
                    mls_group_id: &opened.room.id,
                    peer_identity: None,
                    name_from_invite: None,
                    kind: ChatKind::Group,
                },
                unix_millis(),
            )
        })?;
        Ok::<_, Failure>(Prepared::Built(
            chat_id,
            Join {
                epoch: opened.room.epoch,
                commit: b64url(&commit),
                member_ref,
                delivery_token_hash: token_hash,
            },
        ))
    })();
    if built.is_err() {
        session.discard();
    }
    built
}

/// The cell took the commit: the room becomes a chat, the lander's opener
/// its first line, this device keeps the link with the seat spent (no
/// reseal), and the person's allow and profile go to the room, as one.
fn keep(
    session: &mut Session,
    (chat_id, group_id): (&str, &str),
    token: &EngagementToken,
    key: &[u8; 32],
    opened: &Opened,
) -> Result<Vec<Event>, Failure> {
    let conn = session.store.conn();
    let chat = chats::by_id(conn, chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    let allow = AllowOnJoin::new(&group, opened.agent)?;
    let profile = crate::profile::announce(conn)?;
    let me = session.identity;
    let device = session.net.subject_key();
    let now = session.maintenance.now();
    let lander = &opened.lander;
    let opener = System::EngagementOpener {
        agent: AgentLine {
            key: opened.agent,
            label: lander.agent_label.clone(),
        },
        text: OpenerText {
            title: lander.title.clone(),
            opener: lander.opener.clone(),
            opener_format: lander.opener_format,
        },
    };
    let held = Held {
        mls_id: opened.room.id.clone(),
        room_chat_id: Some(chat_id.to_owned()),
        request_id: None,
        selector: token.selector.clone(),
        host: token.host.clone(),
        secret: token.secret,
        key: *key,
        lander: Some(opened.bundle.lander.clone()),
        seat_open: false,
        bundle_epoch: Some(opened.room.epoch),
        announce: false,
        opened_at: unix_seconds(),
        closes_at: opened.closes_at,
    };
    session.save(|tx| {
        chats::set_group(tx, chat_id, group_id)?;
        let chat = chats::by_id(tx, chat_id)?.ok_or(StoreError::Db)?;
        engagements::remember_room(tx, &opened.room.id, &opened.room.engagement)?;
        engagements::insert(tx, &held, Role::Client)?;
        evidence::welcome(tx, chat_id, &group, now)?;
        let line = messages::system_line(tx, chat_id, opener, unix_millis())?;
        let mut events = apply::refresh(tx, &me, &chat, &group, None, &[], None)?;
        // The sponsor shows by the name the link gave, never as a contact.
        if let Some(name) = crate::text::clean_name(&lander.sponsor_name) {
            members::name_if_unnamed(tx, chat_id, &opened.sponsor, &name)?;
        }
        allow.save(tx, &chat, (&me, &device))?;
        outbox::queue_message(tx, chat_id, None, &profile, unix_seconds())?;
        let names = members::names(tx, chat_id)?;
        events.push(Event::MessagesChanged {
            chat_id: chat_id.to_owned(),
            messages: vec![crate::chats::message(&line, &names, &me)],
        });
        events.push(Event::MembersChanged {
            chat_id: chat_id.to_owned(),
        });
        events.push(Event::ChatsChanged);
        events.push(Event::EngagementsChanged);
        Ok(events)
    })
}
