//! The sponsor's side of an agent's engagement request, in the sponsor room
//! only (docs/guidelines/agents.md A8, A9; docs/guidelines/text.md T1, T2;
//! docs/guidelines/envelopes.md E1, E7). The agent asks and signs nothing;
//! every sponsor device lists the request, one confirms it, and the answer
//! it sends settles the request on the others. The host keeps the link of
//! the room it was engaged for, so it can refresh the bundle too (E9). Two
//! devices that confirm the same request build two rooms: the one whose id
//! sorts higher is closed (close.rs, A10).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::outcome::{PendingEngagement, PendingEngagements, RefuseEngagement};
use crate::agent_account::renewal::is_sponsor_room;
use crate::agent_card::Role;
use crate::agents::held::own_agent;
use crate::agents::outcome::LanderPreview;
use crate::clock::{unix_millis, unix_seconds};
use crate::codec::{new_id, unb64url};
use crate::content::{Body, EngagementRequest, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::invite::{self, Code};
use crate::outcome::{Event, NeedsYouItem};
use crate::receive::Effects;
use crate::session::{Failure, Session};
use crate::store::chats::Chat;
use crate::store::engagements::{self, Held, Request, RequestState, Role as Holder};
use crate::store::{StoreError, account, agents, outbox};
use crate::text::{clean_text, plain_token};

pub const MAX_TITLE: usize = 200;
pub const MAX_PURPOSE: usize = 1_000;
pub const MAX_OPENER: usize = 2_000;

/// The request as a sponsor may confirm it: texts cleaned per T2 and within
/// what a lander holds, a lifetime of 1 to 30 days, a key for a recipient.
pub(crate) fn checked(body: EngagementRequest) -> Option<EngagementRequest> {
    let id_ok = (1..=64).contains(&body.request_id.len())
        && plain_token(&body.request_id)
        && body
            .request_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    let request = EngagementRequest {
        title: clean_text(&body.title),
        purpose: clean_text(&body.purpose),
        opener: clean_text(&body.opener),
        ..body
    };
    let fits = !request.title.is_empty()
        && !request.title.contains('\n')
        && request.title.len() <= MAX_TITLE
        && request.purpose.len() <= MAX_PURPOSE
        && request.opener.len() <= MAX_OPENER;
    let recipient_ok = request
        .recipient
        .as_deref()
        .is_none_or(|key| unb64url(key).is_some_and(|key| key.len() == 32));
    (id_ok
        && fits
        && recipient_ok
        && (1..=super::MAX_LIFETIME_DAYS).contains(&request.lifetime_days)
        && request.opener_format.is_none_or(|format| format == 1))
    .then_some(request)
}

pub(crate) fn preview(body: &EngagementRequest) -> LanderPreview {
    LanderPreview {
        title: body.title.clone(),
        purpose: body.purpose.clone(),
        opener: body.opener.clone(),
        opener_format: body.opener_format,
        recipient: body.recipient.clone(),
        lifetime_days: body.lifetime_days,
        reply_without_asking: body.reply_without_asking,
    }
}

/// The authenticated author of an engagement body.
pub(crate) struct From {
    pub sender: [u8; 32],
    pub subject: [u8; 32],
    pub kind: Kind,
    pub seq: u64,
}

/// An engagement control body in a sponsor room. Anything else, anywhere
/// else or from anyone else is passed over.
pub(crate) fn receive(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    from: &From,
    body: Body,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let me = session.identity;
    // The host hears its sponsor's answers; a sponsor device hears its
    // agent's request (the agent may send, A9) and its other devices' answers.
    let route =
        match session.agent.as_ref() {
            Some(host) => (from.kind == Kind::Device
                && from.sender == host.sponsor
                && host.can_list(chat)
                && is_sponsor_room(group, host, Some(&from.subject))?)
            .then_some((Holder::Agent, None)),
            None => own_agent(session.store.conn(), chat, group, &me)?.and_then(|(agent, card)| {
                match from.kind {
                    Kind::Agent if from.subject == agent.key && card.allows(Role::Send) => {
                        Some((Holder::Sponsor, Some(agent.id)))
                    }
                    Kind::Device if from.sender == me => Some((Holder::Sponsor, None)),
                    _ => None,
                }
            }),
        };
    session.save(|tx| {
        account::set_since(tx, from.seq)?;
        let Some((holder, agent_id)) = route else {
            return Ok(Vec::new());
        };
        // The host's own record of its request's answer (host_events.rs).
        let mut heard = false;
        let changed = match body {
            Body::EngagementRequest(request) => {
                let Some((agent_id, request)) = agent_id.zip(checked(request)) else {
                    return Ok(Vec::new());
                };
                engagements::insert_request(
                    tx,
                    &Request {
                        agent_id,
                        chat_id: chat.id.clone(),
                        body: request,
                        at: unix_millis(),
                        state: RequestState::Pending,
                    },
                )?
            }
            Body::EngagementReady(ready) if from.kind == Kind::Device => {
                if let Code::Engagement { token, key } = invite::read(&ready.link)
                    && let Some(mls_id) = unb64url(&ready.room)
                {
                    let held = Held {
                        mls_id,
                        room_chat_id: None,
                        request_id: Some(ready.request_id.clone()),
                        selector: token.selector,
                        host: token.host,
                        secret: token.secret,
                        key,
                        lander: None,
                        seat_open: true,
                        bundle_epoch: None,
                        announce: false,
                        opened_at: unix_seconds(),
                        closes_at: 0,
                    };
                    if holder == Holder::Agent {
                        heard = super::host_events::ready(
                            tx,
                            &ready.request_id,
                            &held.mls_id,
                            &ready.link,
                        )?;
                    }
                    engagements::insert(tx, &held, holder)?;
                    if holder == Holder::Sponsor {
                        effects.queued |= super::close::close_duplicates(tx, &ready.request_id)?;
                    }
                }
                holder == Holder::Sponsor
                    && engagements::settle_request(
                        tx,
                        &ready.request_id,
                        &[RequestState::Pending, RequestState::Confirmed],
                        RequestState::Ready,
                        None,
                    )?
            }
            Body::EngagementRefused(refused)
                if from.kind == Kind::Device && holder == Holder::Agent =>
            {
                heard = super::host_events::refused(tx, &refused.request_id)?;
                false
            }
            Body::EngagementRefused(refused) if from.kind == Kind::Device => {
                engagements::settle_request(
                    tx,
                    &refused.request_id,
                    &[RequestState::Pending],
                    RequestState::Refused,
                    None,
                )?
            }
            _ => false,
        };
        Ok(if changed && holder == Holder::Sponsor {
            vec![Event::NeedsYouChanged]
        } else if heard {
            vec![Event::ChatsChanged]
        } else {
            Vec::new()
        })
    })
}

/// The Needs You entries: requests that arrived after the `after` row.
pub(crate) fn needing(
    conn: &Connection,
    limit: usize,
    after: i64,
) -> Result<Vec<NeedsYouItem>, StoreError> {
    let mut items = Vec::new();
    for item in listed(conn, limit, after)? {
        items.push(NeedsYouItem::Engagement {
            request_id: item.request_id,
            agent_id: item.agent_id,
            agent_label: item.agent_label,
            chat_id: item.chat_id,
            lander: item.lander,
            at: item.at,
        });
    }
    Ok(items)
}

/// Pending requests whose agent is still active.
fn listed(
    conn: &Connection,
    limit: usize,
    after: i64,
) -> Result<Vec<PendingEngagement>, StoreError> {
    let now = unix_seconds();
    let mut out = Vec::new();
    for request in engagements::pending(conn, after, limit)? {
        let Some(agent) = agents::by_id(conn, &request.agent_id)?
            .filter(|agent| agent.state == agents::State::Active && agent.expires_at > now)
        else {
            continue;
        };
        out.push(PendingEngagement {
            lander: preview(&request.body),
            request_id: request.body.request_id,
            agent_id: agent.id,
            agent_label: agent.label,
            chat_id: request.chat_id,
            at: request.at,
        });
    }
    Ok(out)
}

impl Core {
    /// The agents' requests this account has not answered (A9).
    pub async fn pending_engagements(&self) -> PendingEngagements {
        self.with_session(|session| {
            let items = listed(session.store.conn(), usize::MAX >> 1, i64::MIN)?;
            Ok(PendingEngagements::List { items })
        })
        .await
        .unwrap_or(PendingEngagements::Failed)
    }

    /// Whether this device still owes the agent of the room `chat_id` its
    /// setting and link: from confirming until they are queued in the
    /// sponsor room. A terminal that confirmed waits for this before exit.
    pub async fn engagement_announcing(&self, chat_id: &str) -> bool {
        self.with_session(|session| {
            let conn = session.store.conn();
            let Some(chat) = crate::store::chats::by_id(conn, chat_id)? else {
                return Ok(false);
            };
            Ok(engagements::open_seats(conn)?
                .iter()
                .any(|held| held.announce && held.mls_id == chat.mls_group_id))
        })
        .await
        .unwrap_or(false)
    }

    /// Declines a request; the agent and the other devices hear it.
    pub async fn refuse_engagement(&self, request_id: &str) -> RefuseEngagement {
        let refused = self
            .with_session(|session| {
                Ok(session.store.tx(|tx| {
                    let Some(request) = engagements::request(tx, request_id)?
                        .filter(|request| request.state == RequestState::Pending)
                    else {
                        return Ok(false);
                    };
                    engagements::settle_request(
                        tx,
                        request_id,
                        &[RequestState::Pending],
                        RequestState::Refused,
                        None,
                    )?;
                    let wire = Envelope::new(
                        new_id(),
                        unix_millis(),
                        Body::EngagementRefused(crate::content::EngagementRefused {
                            request_id: request_id.to_owned(),
                        }),
                    );
                    outbox::queue_control(tx, &request.chat_id, &wire, unix_seconds())?;
                    Ok(true)
                })?)
            })
            .await;
        match refused {
            Ok(true) => {
                self.emit(Event::NeedsYouChanged);
                self.inner.wake.notify_one();
                RefuseEngagement::Sent
            }
            Ok(false) => RefuseEngagement::Gone,
            Err(_) => RefuseEngagement::Failed,
        }
    }
}
