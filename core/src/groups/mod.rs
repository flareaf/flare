//! Local group commands authorize and persist intent; the outbox commits it
//! against the latest MLS epoch (ARCHITECTURE.md §4, §7; wireframes
//! 4.1–4.4, 11.2; docs/guidelines/delivery.md D15–D17, D20).

pub(crate) mod apply;
pub(crate) mod build;
mod candidates;
pub(crate) mod claim;
pub(crate) mod create;
mod devices;
pub(crate) mod leave;
pub(crate) mod legacy;

pub(crate) use devices::signed_claim;
use std::collections::HashSet;
use std::sync::Arc;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::engine::Core;
use crate::mls::{GroupState, group_state};
use crate::net::NetError;
use crate::outcome::{ChatKind, CreateGroup, GroupChange, GroupSettings};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{StoreError, members, outbox};
use crate::sync::commit::CommitIntent;
use crate::text::clean_name;

impl Core {
    pub async fn add_members(&self, chat_id: &str, contact_ids: &[String]) -> GroupChange {
        let result = self
            .add_to_group(chat_id, contact_ids)
            .await
            .unwrap_or_else(change_failure);
        self.wake_after_change(result)
    }

    async fn add_to_group(&self, chat_id: &str, ids: &[String]) -> Result<GroupChange, Failure> {
        let plan = self
            .with_session(|session| {
                let (group, state) = match active_group(session, chat_id)? {
                    Ok(group) => group,
                    Err(outcome) => return Ok(Err(outcome)),
                };
                if !state.may_add(&session.identity) {
                    return Ok(Err(GroupChange::NotAllowed));
                }
                let leaves = group.members().count();
                let present = build::identities(&group)?;
                Ok(
                    claim::select(session, ids, &present, state.sensitive, leaves)?
                        .map(|targets| (Arc::clone(&session.net), targets, leaves))
                        .map_err(GroupChange::from),
                )
            })
            .await?;
        let (net, targets, leaves) = match plan {
            Ok(plan) => plan,
            Err(outcome) => return Ok(outcome),
        };
        if targets.is_empty() {
            return Ok(GroupChange::Done);
        }
        let packages = match claim::all(self, &net, &targets, leaves).await {
            Ok(packages) => packages,
            Err(error) => return Ok(error.into()),
        };
        self.with_session(|session| {
            if !Arc::ptr_eq(&session.net, &net) {
                return Err(Failure::State);
            }
            // Claims don't hold the session lock: leave, removal, settings,
            // contact revocation and competing adds can win while they run.
            let (group, state) = match active_group(session, chat_id)? {
                Ok(group) => group,
                Err(outcome) => return Ok(outcome),
            };
            let present = build::identities(&group)?;
            if !state.may_add(&session.identity) && claim::invites_any(&targets, &present) {
                return Ok(GroupChange::NotAllowed);
            }
            if let Err(error) =
                claim::recheck(session.store.conn(), &targets, &present, state.sensitive)?
            {
                return Ok(error.into());
            }
            let packages = claim::new_leaves(packages, &group);
            if !build::fits(group.members().count(), packages.len()) {
                return Ok(GroupChange::Full);
            }
            session.save(|tx| claim::queue_add(tx, chat_id, packages))?;
            Ok(GroupChange::Done)
        })
        .await
    }

    pub async fn remove_members(&self, chat_id: &str, member_ids: &[String]) -> GroupChange {
        let outcome = self
            .with_session(|session| {
                let (_, state) = match active_group(session, chat_id)? {
                    Ok(group) => group,
                    Err(outcome) => return Ok(outcome),
                };
                let ids: HashSet<_> = member_ids.iter().map(String::as_str).collect();
                let roster = members::list(session.store.conn(), chat_id)?;
                let mut members = Vec::new();
                for member in members::matching(&roster, &ids) {
                    if member.identity == session.identity
                        || !state.may_add(&session.identity)
                        || (member.admin && !state.is_admin(&session.identity))
                    {
                        return Ok(GroupChange::NotAllowed);
                    }
                    members.push(b64url(&member.identity));
                }
                if members.len() != ids.len() {
                    return Ok(GroupChange::NotFound);
                }
                if !members.is_empty() {
                    queue(session, chat_id, &CommitIntent::Remove { members })?;
                }
                Ok(GroupChange::Done)
            })
            .await
            .unwrap_or_else(change_failure);
        self.wake_after_change(outcome)
    }

    pub async fn set_group_photo(&self, chat_id: &str, photo: Option<String>) -> GroupChange {
        self.set_group_settings(
            chat_id,
            GroupSettings {
                photo: Some(photo),
                ..GroupSettings::default()
            },
        )
        .await
    }

    pub async fn set_group_settings(&self, chat_id: &str, mut patch: GroupSettings) -> GroupChange {
        if patch.photo.is_some() && !self.media_known() {
            return GroupChange::NotAllowed;
        }
        let outcome = self
            .with_session(|session| {
                let (_, current) = match active_group(session, chat_id)? {
                    Ok(group) => group,
                    Err(outcome) => return Ok(outcome),
                };
                if let Some(name) = &patch.name {
                    patch.name = clean_name(name);
                    if patch.name.is_none() {
                        return Ok(GroupChange::InvalidName);
                    }
                }
                let conn = session.store.conn();
                let roster = members::list(conn, chat_id)?;
                match build::patch_state(conn, &roster, &session.identity, &current, &patch)? {
                    Err(outcome) => return Ok(outcome),
                    Ok(state) if state != current => {
                        queue(session, chat_id, &CommitIntent::Settings { state: patch })?
                    }
                    Ok(_) => (),
                }
                Ok(GroupChange::Done)
            })
            .await
            .unwrap_or_else(change_failure);
        self.wake_after_change(outcome)
    }

    fn wake_after_change(&self, outcome: GroupChange) -> GroupChange {
        if outcome == GroupChange::Done {
            self.inner.wake.notify_one();
        }
        outcome
    }
}

fn queue(session: &mut Session, chat_id: &str, intent: &CommitIntent) -> Result<(), Failure> {
    session.save(|tx| outbox::queue_intent(tx, chat_id, intent, unix_seconds()))
}

fn group_chat(conn: &Connection, id: &str) -> Result<Option<Chat>, StoreError> {
    Ok(chats::by_id(conn, id)?.filter(|chat| {
        chat.kind == ChatKind::Group
            && chat.group_id.is_some()
            && chat.state != ChatState::Superseded
    }))
}

fn load_group(session: &Session, chat: &Chat) -> Result<MlsGroup, Failure> {
    session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)
}

fn active_group(
    session: &Session,
    chat_id: &str,
) -> Result<Result<(MlsGroup, GroupState), GroupChange>, Failure> {
    if session.agent.is_some() {
        return Ok(Err(GroupChange::NotAllowed));
    }
    let Some(chat) = group_chat(session.store.conn(), chat_id)? else {
        return Ok(Err(GroupChange::NotFound));
    };
    match chat.state {
        ChatState::Leaving => return Ok(Err(GroupChange::NotAllowed)),
        ChatState::Active => (),
        _ => return Ok(Err(GroupChange::NotFound)),
    }
    let group = load_group(session, &chat)?;
    if !group.is_active() {
        return Ok(Err(GroupChange::NotFound));
    }
    let state = group_state(&group).ok_or(Failure::Mls)?;
    Ok(Ok((group, state)))
}

fn change_failure(failure: Failure) -> GroupChange {
    match failure {
        Failure::Policy => GroupChange::NotAllowed,
        Failure::Net(NetError::Unreachable) => GroupChange::Unreachable,
        Failure::Net(error) if error.status() == Some(429) => GroupChange::RateLimited,
        _ => GroupChange::Failed,
    }
}

fn create_failure(failure: Failure) -> CreateGroup {
    match failure {
        Failure::Net(NetError::Unreachable) => CreateGroup::Unreachable,
        Failure::Net(error) if error.status() == Some(429) => CreateGroup::RateLimited,
        _ => CreateGroup::Failed,
    }
}

/// One line per member whose new device a commit admitted.
pub(crate) fn joined_events(
    tx: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    evidence: &crate::mls::CommitLeaves,
) -> Result<Option<crate::outcome::Event>, StoreError> {
    apply::system_events(
        tx,
        &chat.id,
        me,
        evidence.joined_devices.iter().map(|identity| {
            crate::store::messages::System::DeviceJoined {
                identity: *identity,
            }
        }),
        crate::clock::unix_millis(),
    )
}
