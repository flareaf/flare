//! Apply one accepted MLS epoch and its ordered presentation atomically,
//! or the commit that removed this device (docs/guidelines/delivery.md D2,
//! D9; envelopes.md E4; agents.md A8, A10; ARCHITECTURE.md §6).

use openmls::prelude::MlsGroup;

use super::{Effects, pass};
use crate::agents::proposal_delivery;
use crate::clock::{unix_millis, unix_seconds};
use crate::device_book::evidence;
use crate::groups::apply::{
    direct_peer, failed_messages, refresh, refresh_direct, refresh_direct_agents,
};
use crate::mls::{self, CommitLeaves, GroupState};
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::members::Names;
use crate::store::messages::{self, System};
use crate::store::{
    account,
    chats::{self, Chat, ChatState},
    epoch_posting, legacy_refs, outbox,
};

pub(super) struct Incoming<'a> {
    pub seq: u64,
    pub previous_epoch: u64,
    pub previous_state: Option<&'a GroupState>,
    pub legacy: bool,
    pub committer: [u8; 32],
    pub left: &'a [[u8; 32]],
    pub welcomed: bool,
    pub evidence: &'a CommitLeaves,
}

pub(super) fn apply(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    commit: Incoming<'_>,
    effects: &mut Effects,
) -> Result<Vec<Event>, Failure> {
    let me = session.me();
    let person = session.agent.is_none();
    let peer_present = if chat.kind == ChatKind::Person {
        match direct_peer(chat, group, &session.identity) {
            Ok(present) => Some(present),
            Err(_) => return pass(session, commit.seq),
        }
    } else {
        None
    };
    let reopened = chat.state == ChatState::Stranded && peer_present == Some(true);
    let send_profile = person && (reopened || (commit.welcomed && chat.kind == ChatKind::Group));
    effects.queued = send_profile;
    effects.reach_dirty = person && reopened;
    effects.upgrade = commit.legacy;
    let upgraded = commit.legacy && !mls::is_legacy(group)?;
    let own_profile = send_profile
        .then(|| crate::profile::announce(session.store.conn()))
        .transpose()?;
    let now = session.maintenance.now();
    let device = session.net.subject_key();
    session.save(|tx| {
        let devices_changed =
            person && evidence::accepted(tx, &chat.id, false, commit.evidence, now)?;
        outbox::unpark(tx, &chat.id, group.epoch().as_u64())?;
        if upgraded {
            legacy_refs::clear(tx, &chat.id)?;
        }
        if let Some(old) = commit.previous_state {
            epoch_posting::remember(tx, &chat.id, commit.previous_epoch, old)?;
        }
        let mut events = if let Some(present) = peer_present {
            let mut events = refresh_direct(tx, &me, chat, present)?;
            events.extend(refresh_direct_agents(
                tx,
                &me,
                chat,
                group,
                Some(commit.committer),
            )?);
            events
        } else {
            refresh(
                tx,
                &me,
                chat,
                group,
                Some(&commit.committer),
                commit.left,
                commit.previous_state,
            )?
        };
        events.extend(crate::groups::joined_events(
            tx,
            chat,
            &me,
            commit.evidence,
        )?);
        effects.queued |= proposal_delivery::merged(tx, chat, group, &device)?;
        if commit.evidence.external {
            crate::engagement::admitted(tx, chat, group, &commit.committer, person)?;
            events.push(Event::EngagementsChanged);
        }
        events.extend(crate::engagement::committed(tx, chat, group)?);
        if devices_changed {
            events.push(Event::DevicesChanged);
        }
        if let Some(profile) = own_profile {
            outbox::queue_message(tx, &chat.id, None, &profile, unix_seconds())?;
        }
        if person && (reopened || commit.welcomed) {
            crate::media::photos::enqueue(tx, &chat.id)?;
        }
        account::set_since(tx, commit.seq)?;
        Ok(events)
    })
}

/// A commit that removed this device: the chat stays, read-only.
pub(super) fn removed(
    session: &mut Session,
    chat: &chats::Chat,
    seq: u64,
    evidence: &CommitLeaves,
) -> Result<Vec<Event>, Failure> {
    let me = session.identity;
    let names = Names::new();
    let now = session.maintenance.now();
    let host = session.agent.is_some();
    let (messages, devices_changed, needs_changed, host_events) = session.save(|tx| {
        let devices_changed = evidence::accepted(tx, &chat.id, false, evidence, now)?;
        let needs_changed = crate::agents::activity::affects_needs_you(tx, &chat.id)?;
        chats::set_state(tx, &chat.id, ChatState::Removed)?;
        if chat.kind == ChatKind::Person {
            legacy_refs::clear(tx, &chat.id)?;
        }
        let ids = outbox::fail_chat(tx, &chat.id)?;
        crate::store::asks::cancel_pending_for_chat(tx, &chat.id)?;
        let mut changed = failed_messages(tx, chat, &ids, &me)?;
        let line = messages::system_line(tx, &chat.id, System::Removed, unix_millis())?;
        changed.push(crate::chats::message(&line, &names, &me));
        let mut host_events = Vec::new();
        if host {
            crate::agents::host::hold::removed(tx, &chat.id, &mut host_events)?;
            // A10: the close commit is what removes an agent from its room.
            crate::engagement::host_events::closed(tx, chat)?;
        }
        account::set_since(tx, seq)?;
        Ok((changed, devices_changed, needs_changed, host_events))
    })?;
    let mut events = vec![
        Event::MessagesChanged {
            chat_id: chat.id.clone(),
            messages,
        },
        Event::ChatsChanged,
    ];
    events.extend(host_events);
    if needs_changed {
        events.push(Event::NeedsYouChanged);
    }
    if chat.kind == ChatKind::Group {
        events.push(Event::MembersChanged {
            chat_id: chat.id.clone(),
        });
    }
    if devices_changed {
        events.push(Event::DevicesChanged);
    }
    Ok(events)
}
