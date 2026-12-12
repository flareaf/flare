//! Remove exactly the chosen live agents, authorized by the authenticated
//! sponsor or the room's settings policy (ARCHITECTURE.md §6; agents.md A4).

use std::collections::BTreeSet;

use openmls::prelude::MlsGroup;

use super::outcome::RemoveAgents;
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;
use crate::engine::Core;
use crate::groups::build::MAX_REFS;
use crate::member_id;
use crate::mls::{self, admitted_leaf, group_state, may_remove_agent};
use crate::session::{Failure, Session};
use crate::store::{chats, chats::ChatState, outbox};
use crate::sync::commit::CommitIntent;

impl Core {
    pub async fn remove_agents(&self, chat_id: &str, member_ids: &[String]) -> RemoveAgents {
        let result = self
            .with_session(|session| queue(session, chat_id, member_ids))
            .await;
        match result {
            Ok(RemoveAgents::Queued) => {
                self.inner.wake.notify_one();
                RemoveAgents::Queued
            }
            Ok(outcome) => outcome,
            Err(_) => RemoveAgents::Failed,
        }
    }
}

fn queue(session: &mut Session, id: &str, member_ids: &[String]) -> Result<RemoveAgents, Failure> {
    if member_ids.len() > MAX_REFS || member_ids.iter().any(|id| id.len() != 22) {
        return Ok(RemoveAgents::NotAllowed);
    }
    let Some(chat) = chats::by_id(session.store.conn(), id)?
        .filter(|chat| chat.state == ChatState::Active && chat.group_id.is_some())
    else {
        return Ok(RemoveAgents::NoSuchChat);
    };
    let Some(group) = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(MlsGroup::is_active)
    else {
        return Ok(RemoveAgents::NoSuchChat);
    };
    let own = group.own_leaf_node().ok_or(Failure::Mls)?;
    let actor = admitted_leaf(own.credential(), own.signature_key().as_slice())?;
    let state = group_state(&group);
    let mut targets: BTreeSet<_> = member_ids.iter().map(String::as_str).collect();
    let mut agents = Vec::with_capacity(targets.len());
    for member in mls::members(&group) {
        let (_, target) = member?;
        if target.kind == Kind::Agent && targets.remove(member_id(&target.subject_key).as_str()) {
            if !may_remove_agent(state.as_ref(), &actor, &target) {
                return Ok(RemoveAgents::NotAllowed);
            }
            agents.push(b64url(&target.subject_key));
        }
    }
    if !targets.is_empty() {
        return Ok(RemoveAgents::NotAllowed);
    }
    if agents.is_empty() {
        return Ok(RemoveAgents::Removed);
    }
    session.save(|tx| {
        outbox::queue_intent(
            tx,
            &chat.id,
            &CommitIntent::RemoveAgents { agents },
            unix_seconds(),
        )
    })?;
    Ok(RemoveAgents::Queued)
}
