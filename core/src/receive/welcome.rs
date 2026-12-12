//! Join or rejoin from the cell's Welcome (docs/guidelines/delivery.md
//! D2, D15; docs/guidelines/envelopes.md E2, E4; docs/guidelines/agents.md
//! A8; wireframe 4.1).

use crate::agents::scope::{Admit, admits};
use crate::clock::{unix_millis, unix_seconds};
use crate::device_book::evidence;
use crate::groups::apply::{refresh, refresh_direct_agents};
use crate::net::mailbox::Item;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState, NewChat};
use crate::store::messages::{self, System};
use crate::store::{StoreError, account, epoch_posting, legacy_refs, outbox};

pub(super) fn ignore(session: &Session, chat: &Chat) -> Result<bool, Failure> {
    Ok(chat.state == ChatState::Superseded
        || (chat.state == ChatState::Leaving
            && session
                .mls
                .load_group(&chat.mls_group_id)?
                .is_some_and(|group| group.is_active())))
}

pub(super) fn apply(
    session: &mut Session,
    item: &Item,
    group_id: &str,
    tree: Option<&[u8]>,
) -> Result<Vec<Event>, Failure> {
    let existing = chats::by_group(session.store.conn(), group_id)?;
    if let Some(chat) = &existing
        && ignore(session, chat)?
    {
        return super::pass(session, item.seq);
    }
    let person = session.agent.is_none();
    let previous = match &existing {
        Some(chat) => session.mls.load_group(&chat.mls_group_id)?,
        None => None,
    };
    let Ok((staged, others, state, reusable)) =
        session
            .mls
            .stage_ordinary_welcome(&item.bytes, tree, previous.as_ref())
    else {
        return super::pass(session, item.seq);
    };
    let stranded_welcome = previous.is_none()
        && existing
            .as_ref()
            .is_some_and(|chat| chat.state == ChatState::Stranded);
    if stranded_welcome
        && let Some(chat) = &existing
        && !super::stranded::accepts_stranded_welcome(session, chat, &staged, reusable)?
    {
        return super::pass(session, item.seq);
    }
    let agent = state
        .as_ref()
        .and_then(|state| state.agent_chat.as_deref())
        .and_then(crate::codec::unb64url)
        .and_then(|key| <[u8; 32]>::try_from(key).ok());
    let (kind, peer) = if let Some(host) = &session.agent {
        let Some(route) = host_route(host, &staged, &others, state.as_ref(), agent.as_ref())?
        else {
            return super::pass(session, item.seq);
        };
        if route.0 == ChatKind::Agent
            && existing.is_none()
            && chats::has_sponsor_room(session.store.conn())?
        {
            return super::pass(session, item.seq);
        }
        route
    } else if let Some(agent) = agent.as_ref() {
        if !others.contains(agent) && existing.is_none() {
            return super::pass(session, item.seq);
        }
        (ChatKind::Agent, Some(agent))
    } else {
        match (state.is_some(), others.as_slice()) {
            (true, _) => (ChatKind::Group, None),
            (false, [peer]) => (ChatKind::Person, Some(peer)),
            _ => return super::pass(session, item.seq),
        }
    };
    let peer = peer.copied();
    if existing.as_ref().is_some_and(|chat| {
        chat.kind != kind
            || chat.peer_identity.as_deref() != peer.as_ref().map(<[u8; 32]>::as_slice)
    }) {
        return super::pass(session, item.seq);
    }
    let mls_group_id = staged.group_context().group_id().as_slice();
    if (kind == ChatKind::Person || !person && kind == ChatKind::Agent)
        && !stranded_welcome
        && let Some(chat) = &existing
        && chat.mls_group_id != mls_group_id
        && (!person && kind == ChatKind::Agent
            || staged
                .group_context()
                .extensions()
                .unknown(crate::mls::AGENT_CARDS_CONTEXT)
                .is_some()
            || crate::store::members::has_agent_history(session.store.conn(), &chat.id)?)
    {
        return super::pass(session, item.seq);
    }
    if chats::mls_bound_elsewhere(session.store.conn(), mls_group_id, group_id)? {
        return super::pass(session, item.seq);
    }
    let Ok(group) = session.mls.install_welcome(staged, previous) else {
        return super::pass(session, item.seq);
    };
    let mls_group_id = group.group_id().as_slice();
    let arrived_at = unix_millis();
    let now = session.maintenance.now();
    let chat_id = existing
        .as_ref()
        .map_or_else(crate::codec::new_id, |chat| chat.id.clone());
    let me = session.me();
    let profile = person
        .then(|| crate::profile::announce(session.store.conn()))
        .transpose()?;
    // A8: the room's grant is what admits its agent, read later where the
    // group is not at hand (the host's room list, settings routing).
    let engagement = state.and_then(|state| state.engagement);
    let events = session.save(|tx| {
        if let Some(engagement) = &engagement {
            crate::store::engagements::remember_room(tx, mls_group_id, engagement)?;
        }
        let mut events = Vec::new();
        if existing.is_some() {
            chats::rejoined(tx, &chat_id, mls_group_id)?;
            // An authenticated direct Welcome seats both accounts: posting
            // reopens whatever the row held before.
            if kind == ChatKind::Person {
                chats::set_can_post(tx, &chat_id, true)?;
                legacy_refs::clear(tx, &chat_id)?;
            }
            epoch_posting::clear(tx, &chat_id)?;
            let line = messages::system_line(tx, &chat_id, System::Rejoined, arrived_at)?;
            events.push(super::line_event(chat_id.clone(), &line, &me));
        } else {
            chats::insert(
                tx,
                &NewChat {
                    id: &chat_id,
                    mls_group_id,
                    group_id: Some(group_id),
                    peer_identity: peer.as_ref().map(<[u8; 32]>::as_slice),
                    name_from_invite: None,
                    kind,
                },
                arrived_at,
            )?;
            if let Some(peer) = peer.as_ref().filter(|_| person && kind == ChatKind::Person) {
                chats::supersede(tx, peer, &chat_id)?;
                crate::store::requests::asks_expire(tx, unix_seconds())?;
                let hint = crate::store::requests::ask_take(tx, peer)?;
                if crate::requests::connected(tx, peer, &chat_id, hint.as_deref())? {
                    events.push(Event::RequestsChanged);
                }
            }
        }
        if person {
            evidence::welcome(tx, &chat_id, &group, now)?;
        }
        outbox::unpark(tx, &chat_id, group.epoch().as_u64())?;
        if matches!(kind, ChatKind::Group | ChatKind::Agent) {
            let chat = chats::by_id(tx, &chat_id)?.ok_or(StoreError::Db)?;
            events.extend(refresh(tx, &me, &chat, &group, None, &[], None)?);
        } else {
            let chat = chats::by_id(tx, &chat_id)?.ok_or(StoreError::Db)?;
            events.extend(refresh_direct_agents(tx, &me, &chat, &group, None)?);
            events.push(Event::ChatsChanged);
        }
        if person && crate::history::receive::merge_pending(tx, group_id, &chat_id)? {
            events.push(Event::DevicesChanged);
        }
        if let Some(profile) = profile {
            outbox::queue_message(tx, &chat_id, None, &profile, unix_seconds())?;
        }
        account::set_since(tx, item.seq)?;
        Ok(events)
    })?;
    if let (Some(host), Some(engagement)) = (session.agent.as_mut(), engagement) {
        host.engagements.insert(mls_group_id.to_vec(), engagement);
    }
    Ok(events)
}

type HostRoute<'a> = (ChatKind, Option<&'a [u8; 32]>);

/// E4 has already checked the tree and its signer. Compare what was actually
/// admitted with the host's own signed scope; a Welcome cannot widen it. An
/// engagement room leaves the card unchanged and admits by its grant (A8).
fn host_route<'a>(
    host: &'a crate::session::AgentSelf,
    staged: &openmls::prelude::StagedWelcome,
    humans: &'a [[u8; 32]],
    room: Option<&crate::mls::GroupState>,
    private: Option<&[u8; 32]>,
) -> Result<Option<HostRoute<'a>>, Failure> {
    let context = staged.group_context();
    let Some(card) = crate::mls::card_bytes(context.extensions(), &host.key)?
        .and_then(|bytes| crate::agent_card::verify(bytes).ok())
    else {
        return Ok(None);
    };
    let mut issued = card;
    if issued.expires_at > host.card.expires_at {
        return Ok(None);
    }
    // A delayed Welcome may use a ticket that was still live before renewal.
    issued.expires_at = host.card.expires_at;
    if issued != host.card {
        return Ok(None);
    }
    if let Some(subject) = private {
        return Ok((subject == &host.key && humans == [host.sponsor])
            .then_some((ChatKind::Agent, Some(&host.sponsor))));
    }
    let mls_id = context.group_id().as_slice();
    if admits(&host.card, room, mls_id) == Admit::No {
        return Ok(None);
    }
    if room.is_some() {
        return Ok(Some((ChatKind::Group, None)));
    }
    Ok((humans.len() == 2 && humans.contains(&host.sponsor))
        .then(|| humans.iter().find(|peer| *peer != &host.sponsor))
        .flatten()
        .map(|peer| (ChatKind::Person, Some(peer))))
}
