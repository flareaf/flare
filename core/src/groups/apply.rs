//! Project an admitted MLS tree to the encrypted roster and timeline, in
//! the same transaction as the epoch (ARCHITECTURE.md §1, §4, §7;
//! docs/guidelines/envelopes.md E2, E3; docs/guidelines/text.md T1, T3).

use std::collections::{BTreeMap, HashSet};

use openmls::prelude::MlsGroup;
use rusqlite::{Connection, params};

use crate::agents::timeline::{self, Removal};
use crate::clock::unix_millis;
use crate::codec::b64url;
use crate::credential::Kind;
use crate::mls::{
    self, AGENT_CARDS_CONTEXT, AgentPolicy, GroupState, MlsError, group_state, member_key,
};
use crate::outcome::{ChangeKind, ChatKind, Event, Message};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::members::{self, Member, MemberKind, Names};
use crate::store::messages::{self, State, System};
use crate::store::{StoreError, account, contacts, outbox};
use crate::sync::commit::CommitIntent;
use crate::text::clean_name;

/// Reach is exclusively a peer's gift to this device's account in a 1:1.
pub(crate) fn reach_counts(chat: &Chat, sender: &[u8; 32]) -> bool {
    chat.kind == ChatKind::Person && chat.peer_identity.as_deref() == Some(sender.as_slice())
}

/// A direct is bound to those two accounts, even when one has no MLS leaves.
pub(crate) fn direct_peer(chat: &Chat, group: &MlsGroup, me: &[u8; 32]) -> Result<bool, MlsError> {
    let peer = chat.peer_identity.as_deref().ok_or(MlsError::Policy)?;
    let mut present = false;
    for leaf in mls::members(group) {
        let (_, leaf) = leaf?;
        if leaf.kind == Kind::Agent {
            continue;
        }
        if leaf.identity.as_slice() == peer {
            present = true;
        } else if leaf.identity != *me {
            return Err(MlsError::Policy);
        }
    }
    Ok(present)
}

/// Close posting but keep consuming commits so an ordered Add can reopen it.
pub(crate) fn refresh_direct(
    tx: &Connection,
    me: &[u8; 32],
    chat: &Chat,
    has_peer: bool,
) -> Result<Vec<Event>, StoreError> {
    let state = match (chat.state, has_peer) {
        (ChatState::Stranded, true) => ChatState::Active,
        (ChatState::Active, false) => ChatState::Stranded,
        _ => return Ok(Vec::new()),
    };
    chats::set_state(tx, &chat.id, state)?;
    let mut events = Vec::new();
    if state == ChatState::Stranded {
        // A queued grant might not have reached the peer. Offer it again after
        // re-admission rather than keeping application items ahead of commits.
        contacts::reset_chat_reach(tx, &chat.id)?;
        let ids = outbox::fail_chat_messages(tx, &chat.id)?;
        crate::store::asks::cancel_pending_for_chat(tx, &chat.id)?;
        let failed = failed_messages(tx, chat, &ids, me)?;
        if !failed.is_empty() {
            events.push(Event::MessagesChanged {
                chat_id: chat.id.clone(),
                messages: failed,
            });
        }
    }
    events.push(Event::MembersChanged {
        chat_id: chat.id.clone(),
    });
    if crate::agents::activity::affects_needs_you(tx, &chat.id)? {
        events.push(Event::NeedsYouChanged);
    }
    events.push(Event::ChatsChanged);
    Ok(events)
}

pub(crate) fn failed_messages(
    tx: &Connection,
    chat: &Chat,
    ids: &[String],
    me: &[u8; 32],
) -> Result<Vec<Message>, StoreError> {
    let names = Names::new();
    let mut failed = Vec::with_capacity(ids.len());
    for id in ids {
        messages::set_state(tx, &chat.id, id, State::Failed)?;
        if let Some(stored) = messages::get(tx, &chat.id, id)? {
            failed.push(crate::chats::message_for(tx, chat, &stored, &names, me)?);
        }
    }
    Ok(failed)
}

pub(crate) enum CommitFailure<'a> {
    Policy,
    Refused(&'a str),
}

/// Group intents leave an actionable timeline result when settlement fails.
/// The caller gives the typed problem code, never its description or body.
pub(crate) fn failed_line(cause: CommitFailure<'_>, intent: &CommitIntent) -> Option<System> {
    let change = match intent {
        CommitIntent::Add { .. }
        | CommitIntent::Readmit { .. }
        | CommitIntent::AdmitAgent { .. }
        | CommitIntent::AddAgent { .. } => ChangeKind::Add,
        CommitIntent::Remove { .. }
        | CommitIntent::RemoveLeaves { .. }
        | CommitIntent::RemoveAgents { .. }
        | CommitIntent::Leave { .. } => ChangeKind::Remove,
        CommitIntent::Settings { .. } | CommitIntent::CloseEngagement => ChangeKind::Settings,
        CommitIntent::ClearRevocations { resume, .. } => return failed_line(cause, resume),
        CommitIntent::Create
        | CommitIntent::Update
        | CommitIntent::UpgradeDirect
        | CommitIntent::MaintainLeaves { .. } => return None,
    };
    Some(match cause {
        CommitFailure::Policy => System::ChangeNotAllowed { change },
        CommitFailure::Refused(code) => System::Refused {
            code: code.to_owned(),
            change,
        },
    })
}

/// `old` is the state before a real commit. A Welcome (including rejoin) has
/// no local membership diff or committer, so it never invents change lines.
pub(crate) fn refresh(
    tx: &Connection,
    identity: &[u8; 32],
    chat: &Chat,
    group: &MlsGroup,
    by: Option<&[u8; 32]>,
    left: &[[u8; 32]],
    old: Option<&GroupState>,
) -> Result<Vec<Event>, StoreError> {
    if !matches!(chat.kind, ChatKind::Group | ChatKind::Agent) || !group.is_active() {
        return Ok(Vec::new());
    }
    let state = group_state(group).ok_or(StoreError::Db)?;
    let name = clean_name(&state.name);
    let now = unix_millis();
    let agent_changed = keep_cards(tx, group, now / 1000)?;
    let previous = members::list(tx, &chat.id)?;
    let roster = roster(tx, identity, group, Some(&state), &previous)?;
    let can_post = state.may_post(identity)
        && (chat.kind != ChatKind::Agent
            || roster.iter().any(|member| {
                member.kind == MemberKind::Agent
                    && chat.peer_identity.as_deref() == Some(member.identity.as_slice())
            }));
    let photo_changed = chat.group_photo != state.photo;
    let changed = agent_changed
        || previous != roster
        || chat.name != name
        || chat.can_post != can_post
        || photo_changed;
    if !changed && old == Some(&state) {
        return Ok(Vec::new());
    }
    if previous != roster {
        members::replace_all(tx, &chat.id, &previous, &roster, now)?;
    }
    if chat.name != name {
        tx.execute(
            "UPDATE chats SET name = ?2 WHERE id = ?1",
            params![chat.id, name],
        )?;
    }
    if photo_changed {
        tx.execute(
            "UPDATE chats SET group_photo = ?2 WHERE id = ?1",
            params![chat.id, state.photo],
        )?;
    }
    if chat.can_post != can_post {
        crate::store::chats::set_can_post(tx, &chat.id, can_post)?;
    }
    let mut events = vec![
        Event::MembersChanged {
            chat_id: chat.id.clone(),
        },
        Event::ChatsChanged,
    ];
    if chat.kind == ChatKind::Agent
        && crate::agents::state::finish_chat(tx, &chat.id, identity, now / 1000)?
    {
        events.push(Event::AgentsChanged);
    }
    if let (Some(old), Some(by)) = (old, by) {
        let mut lines = diff(&previous, &roster, *by, left);
        let closing = |state: &GroupState| state.engagement.as_ref().is_some_and(|e| e.closed);
        // The close commit says only that the room closed (A10), never who
        // removed its agent or that a setting changed.
        let closed = !closing(old) && closing(&state);
        let removal = if closed {
            Removal::Close
        } else if old.agents != AgentPolicy::Forbid && state.agents == AgentPolicy::Forbid {
            Removal::Forbid
        } else {
            Removal::Each
        };
        lines.extend(timeline::membership_lines(
            group, &previous, &roster, *by, removal,
        )?);
        let stated_forbid = lines
            .iter()
            .any(|line| matches!(line, System::AgentsForbidden { .. }));
        if let Some(name) = name.filter(|name| clean_name(&old.name).as_ref() != Some(name)) {
            lines.push(System::GroupRenamed { by: *by, name });
        }
        if !closed && settings_changed(old, &state, &roster, !stated_forbid) {
            lines.push(System::SettingsChanged { by: *by });
        }
        events.extend(system_events(tx, &chat.id, identity, lines, now)?);
    }
    Ok(events)
}

pub(crate) fn refresh_direct_agents(
    tx: &Connection,
    identity: &[u8; 32],
    chat: &Chat,
    group: &MlsGroup,
    by: Option<[u8; 32]>,
) -> Result<Vec<Event>, StoreError> {
    if chat.agents == 0 && group.extensions().unknown(AGENT_CARDS_CONTEXT).is_none() {
        return Ok(Vec::new());
    }
    let now = unix_millis();
    let agent_changed = keep_cards(tx, group, now / 1000)?;
    let previous = members::list(tx, &chat.id)?;
    let roster = roster(tx, identity, group, None, &previous)?;
    if !agent_changed && previous == roster {
        return Ok(Vec::new());
    }
    if previous != roster {
        members::replace_all(tx, &chat.id, &previous, &roster, now)?;
    }
    let mut events = vec![
        Event::ChatsChanged,
        Event::MembersChanged {
            chat_id: chat.id.clone(),
        },
    ];
    if let Some(by) = by {
        let lines = timeline::membership_lines(group, &previous, &roster, by, Removal::Each)?;
        events.extend(system_events(tx, &chat.id, identity, lines, now)?);
    }
    Ok(events)
}

fn keep_cards(tx: &Connection, group: &MlsGroup, now: u64) -> Result<bool, StoreError> {
    let mut changed = false;
    for (card, bytes) in mls::cards_of(group).map_err(|_| StoreError::Db)? {
        changed |= crate::store::agent_cards::keep(tx, &card, &bytes, now)?;
    }
    Ok(changed)
}

pub(crate) fn system_events(
    tx: &Connection,
    chat_id: &str,
    identity: &[u8; 32],
    lines: impl IntoIterator<Item = System>,
    now: u64,
) -> Result<Option<Event>, StoreError> {
    let mut lines = lines.into_iter().peekable();
    if lines.peek().is_none() {
        return Ok(None);
    }
    let names = members::names(tx, chat_id)?;
    let mut messages = Vec::with_capacity(lines.size_hint().0);
    for line in lines {
        let stored = messages::system_line(tx, chat_id, line, now)?;
        messages.push(crate::chats::message(&stored, &names, identity));
    }
    Ok(Some(Event::MessagesChanged {
        chat_id: chat_id.to_owned(),
        messages,
    }))
}

fn roster(
    conn: &Connection,
    me: &[u8; 32],
    group: &MlsGroup,
    state: Option<&GroupState>,
    previous: &[Member],
) -> Result<Vec<Member>, StoreError> {
    let mut members = BTreeMap::new();
    for member in mls::members(group) {
        let (_, leaf) = member.map_err(|_| StoreError::Db)?;
        let identity = member_key(&leaf);
        let kind = match leaf.kind {
            Kind::Device => MemberKind::Person,
            Kind::Agent => MemberKind::Agent,
        };
        members.entry(identity).or_insert(kind);
    }
    members
        .into_iter()
        .map(|(identity, kind)| {
            let known = previous
                .binary_search_by_key(&identity, |member| member.identity)
                .ok()
                .and_then(|index| previous[index].name.as_deref());
            let name = if kind == MemberKind::Agent {
                crate::store::agent_cards::get(conn, &identity)?.map(|card| card.shown_label())
            } else if let Some(name) = known {
                Some(name.to_owned())
            } else if &identity == me {
                account::get(conn)?.and_then(|account| clean_name(&account.name))
            } else {
                contacts::row_by_identity(conn, &identity)?
                    .and_then(|row| row.name)
                    .and_then(|name| clean_name(&name))
            };
            let admin =
                kind == MemberKind::Person && state.is_some_and(|state| state.is_admin(&identity));
            Ok(Member {
                identity,
                name,
                kind,
                admin,
            })
        })
        .collect()
}

fn diff(previous: &[Member], current: &[Member], by: [u8; 32], left: &[[u8; 32]]) -> Vec<System> {
    let before: HashSet<_> = previous.iter().map(|row| row.identity).collect();
    let after: HashSet<_> = current.iter().map(|row| row.identity).collect();
    let added: Vec<_> = current
        .iter()
        .filter(|row| row.kind == MemberKind::Person)
        .map(|row| row.identity)
        .filter(|key| !before.contains(key))
        .collect();
    let mut lines = Vec::new();
    if !added.is_empty() {
        lines.push(System::MemberAdded { by, members: added });
    }
    let mut removed = Vec::new();
    for member in previous
        .iter()
        .filter(|row| row.kind == MemberKind::Person)
        .map(|row| row.identity)
        .filter(|key| !after.contains(key))
    {
        if left.contains(&member) {
            lines.push(System::MemberLeft { member });
        } else {
            removed.push(member);
        }
    }
    if !removed.is_empty() {
        lines.push(System::MemberRemoved {
            by,
            members: removed,
        });
    }
    lines
}

fn settings_changed(
    old: &GroupState,
    state: &GroupState,
    roster: &[Member],
    say_agent_policy: bool,
) -> bool {
    old.sensitive != state.sensitive || (say_agent_policy && old.agents != state.agents) || old.photo != state.photo ||
        old.add_members != state.add_members || old.change_settings != state.change_settings ||
        old.send_messages != state.send_messages || old.link_asks_admins != state.link_asks_admins ||
        old.posting_agents != state.posting_agents || old.agents_answer_people_only != state.agents_answer_people_only ||
        // Removing a member also drops their admin entry, without a settings edit.
        (old.admins != state.admins && roster.iter().any(|member| {
            let key = b64url(&member.identity);
            old.admins.contains(&key) != state.admins.contains(&key)
        }))
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
