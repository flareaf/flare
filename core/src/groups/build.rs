//! Turn durable group intents into changes against the current MLS epoch.
//! Delivery refs come only from key package claims and 0xF1A1
//! (docs/guidelines/delivery.md D15–D17, D20; ARCHITECTURE.md §4, §7).

#[path = "admit_build.rs"]
mod admit;

pub(crate) use admit::{add, recheck_staged_add};

use std::collections::{BTreeSet, HashSet};

use openmls::prelude::{LeafNodeIndex, MlsGroup, Proposal, Sender};
use rusqlite::Connection;

use super::candidates::unverified_members;
use crate::clock::unix_seconds;
use crate::codec::{b64url, unb64url};
use crate::contacts::member_id;
use crate::credential::Kind;
use crate::mls::{self, Change, GroupState, group_state, member_key};
use crate::outcome::{GroupChange, GroupSettings};
use crate::session::{Failure, Session};
use crate::store::members::{self, Member, MemberKind};
use crate::store::{StoreError, chats, chats::Chat, outbox};
use crate::sync::commit::CommitIntent;

/// Welcome and Remove refs share one cell limit (D20).
pub(crate) const MAX_REFS: usize = 100;
const MAX_LEAVES: usize = 1000;
// Task 48's picker and command bound the encoded JPEG, not its decoded size.
const PHOTO_TEXT_MAX: usize = 8192;

pub(crate) type Built = Result<Option<(Change, Vec<String>)>, Failure>;

pub(crate) fn fits(leaves: usize, adding: usize) -> bool {
    leaves.saturating_add(adding) <= MAX_LEAVES
}

pub(super) fn identities(group: &MlsGroup) -> Result<HashSet<[u8; 32]>, Failure> {
    mls::members(group)
        .map(|member| {
            member
                .map(|(_, leaf)| member_key(&leaf))
                .map_err(Failure::from)
        })
        .collect()
}

/// Only the accepted Welcome's refs may be dropped from the queued intent.
pub(crate) fn continue_add(
    tx: &Connection,
    chat_id: &str,
    group: &MlsGroup,
    intent: &CommitIntent,
) -> Result<(), StoreError> {
    let CommitIntent::Add { key_packages } = intent else {
        return Ok(());
    };
    if !chats::target_by_id(tx, chat_id)?.is_some_and(|chat| chat.state == chats::ChatState::Active)
    {
        return Ok(());
    }
    let refs = mls::admitted_refs(group).map_err(|_| StoreError::Db)?;
    let admitted: HashSet<_> = refs.0.values().map(String::as_str).collect();
    let key_packages: Vec<_> = key_packages
        .iter()
        .filter(|held| !admitted.contains(held.server_ref.as_str()))
        .cloned()
        .collect();
    if !key_packages.is_empty() {
        outbox::queue_intent(
            tx,
            chat_id,
            &CommitIntent::Add { key_packages },
            unix_seconds(),
        )?;
    }
    Ok(())
}

pub(crate) fn remove(
    _session: &mut Session,
    _chat: &Chat,
    group: &MlsGroup,
    members: &[String],
) -> Built {
    let members = keys(members)?;
    let mut indices = Vec::new();
    for member in mls::members(group) {
        let (index, leaf) = member?;
        if members.contains(&member_key(&leaf)) {
            indices.push(index);
            if indices.len() == MAX_REFS {
                break;
            }
        }
    }
    Ok(removal(indices))
}

pub(crate) fn remove_own_leaves(session: &Session, group: &MlsGroup, leaves: &[String]) -> Built {
    let keys = keys(leaves)?;
    let mut indices = Vec::new();
    for member in mls::members(group) {
        let (index, leaf) = member?;
        if keys.contains(&leaf.subject_key) {
            if index == group.own_leaf_index()
                || leaf.kind != Kind::Device
                || leaf.identity != session.identity
            {
                return Err(Failure::Policy);
            }
            indices.push(index);
        }
    }
    Ok(removal(indices))
}
pub(crate) fn leave(_session: &mut Session, _chat: &Chat, group: &MlsGroup, member: &str) -> Built {
    let member = decode_key(member)?;
    let mut indices = mls::self_removals(group, &member)?;
    if indices.len() != mls::leaves_of(group, &member).len() {
        // The proposal store was cleared by an unrelated epoch, or some of
        // this person's device proposals are still on the way. Don't replace
        // a voluntary removal with an inline admin removal.
        return Ok(None);
    }
    if indices.len() > MAX_REFS {
        // Leave a proposing device in the tree until the last batch. It can
        // authorize the rest again after this commit clears the proposal store.
        let targets: HashSet<_> = indices.iter().map(|index| index.u32()).collect();
        let proposers: HashSet<_> = group
            .pending_proposals()
            .filter_map(|queued| match (queued.proposal(), queued.sender()) {
                (Proposal::Remove(remove), Sender::Member(sender))
                    if targets.contains(&remove.removed().u32())
                        && targets.contains(&sender.u32()) =>
                {
                    Some(sender.u32())
                }
                _ => None,
            })
            .collect();
        indices.sort_by_key(|index| proposers.contains(&index.u32()));
        indices.truncate(MAX_REFS);
    }
    Ok(removal(indices))
}

fn removal(removes: Vec<LeafNodeIndex>) -> Option<(Change, Vec<String>)> {
    (!removes.is_empty()).then_some((
        Change {
            removes,
            ..Change::default()
        },
        Vec::new(),
    ))
}

/// Continue a removal only after its earlier capped commit was accepted.
/// Resolving accounts again handles devices added or removed in the meantime.
pub(crate) fn continue_remove(
    tx: &Connection,
    chat_id: &str,
    group: &MlsGroup,
    intent: &CommitIntent,
) -> Result<(), StoreError> {
    let CommitIntent::Remove { members } = intent else {
        return Ok(());
    };
    let present = identities(group).map_err(|_| StoreError::Db)?;
    let members: Vec<_> = members
        .iter()
        .filter(|key| decode_key(key).is_ok_and(|key| present.contains(&key)))
        .cloned()
        .collect();
    if !members.is_empty()
        && chats::by_id(tx, chat_id)?.is_some_and(|chat| chat.state == chats::ChatState::Active)
    {
        outbox::queue_intent(
            tx,
            chat_id,
            &CommitIntent::Remove { members },
            unix_seconds(),
        )?;
    }
    Ok(())
}

pub(crate) fn settings(
    session: &mut Session,
    chat: &Chat,
    group: &MlsGroup,
    patch: &GroupSettings,
) -> Built {
    let current = group_state(group).ok_or(Failure::Mls)?;
    let conn = session.store.conn();
    let roster = members::list(conn, &chat.id)?;
    match patch_state(conn, &roster, &session.identity, &current, patch)? {
        Ok(state) if state != current => {
            let mut removes = Vec::new();
            if state.agents == crate::mls::AgentPolicy::Forbid {
                for leaf in mls::members(group) {
                    let (index, leaf) = leaf?;
                    if leaf.kind == Kind::Agent {
                        removes.push(index);
                    }
                }
            }
            Ok(Some((
                Change {
                    state: Some(state),
                    removes,
                    ..Change::default()
                },
                Vec::new(),
            )))
        }
        Ok(_) => Ok(None),
        Err(GroupChange::Unverified { .. }) => Err(Failure::Unverified),
        Err(_) => Err(Failure::Policy),
    }
}

/// Apply only the requested fields afresh; a concurrent settings change to
/// another field must survive. Both queueing and rebuilding run these checks.
pub(super) fn patch_state(
    conn: &Connection,
    roster: &[Member],
    me: &[u8; 32],
    current: &GroupState,
    patch: &GroupSettings,
) -> Result<Result<GroupState, GroupChange>, StoreError> {
    let mut next = current.clone();
    if let Some(name) = &patch.name {
        next.name.clone_from(name);
    }
    if let Some(photo) = &patch.photo {
        if photo.as_ref().is_some_and(|value| {
            value.len() > PHOTO_TEXT_MAX
                || unb64url(value).is_none_or(|bytes| !bytes.starts_with(&[0xff, 0xd8, 0xff]))
        }) {
            return Ok(Err(GroupChange::Failed));
        }
        next.photo.clone_from(photo);
    }
    next.sensitive = patch.sensitive.unwrap_or(current.sensitive);
    next.agents = patch.agent_policy.unwrap_or(current.agents);
    next.add_members = patch.add_members.unwrap_or(current.add_members);
    next.change_settings = patch.change_settings.unwrap_or(current.change_settings);
    next.send_messages = patch.send_messages.unwrap_or(current.send_messages);
    next.agents_answer_people_only = patch
        .agents_answer_people_only
        .unwrap_or(current.agents_answer_people_only);
    if let Some(changes) = &patch.admin_changes {
        let mut admins: BTreeSet<_> = current.admins.iter().cloned().collect();
        let mut matched = 0;
        let mut changed = false;
        for member in roster.iter().filter(|row| row.kind == MemberKind::Person) {
            let Some(admin) = changes.get(&member_id(&member.identity)) else {
                continue;
            };
            matched += 1;
            let key = b64url(&member.identity);
            changed |= if *admin {
                admins.insert(key)
            } else {
                admins.remove(&key)
            };
        }
        if matched != changes.len() {
            return Ok(Err(GroupChange::NotFound));
        }
        if changed {
            next.admins = admins.into_iter().collect();
        }
    }
    let general = next.name != current.name
        || next.photo != current.photo
        || next.sensitive != current.sensitive
        || next.agents != current.agents
        || next.agents_answer_people_only != current.agents_answer_people_only;
    let restricted = next.admins != current.admins
        || next.add_members != current.add_members
        || next.change_settings != current.change_settings
        || next.send_messages != current.send_messages;
    if (general && !current.may_change_settings(me))
        || (restricted && !current.may_manage_permissions(me))
    {
        return Ok(Err(GroupChange::NotAllowed));
    }
    if next.sensitive && !current.sensitive {
        let names = unverified_members(conn, roster, me)?;
        if !names.is_empty() {
            return Ok(Err(GroupChange::Unverified { names }));
        }
    }
    Ok(Ok(next))
}

fn keys(members: &[String]) -> Result<HashSet<[u8; 32]>, Failure> {
    members.iter().map(|text| decode_key(text)).collect()
}

fn decode_key(text: &str) -> Result<[u8; 32], Failure> {
    unb64url(text)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(Failure::State)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_many_devices_do_not_fit() {
        assert!(fits(999, 1));
        assert!(!fits(999, 2));
        assert!(!fits(1, usize::MAX));
    }
}
