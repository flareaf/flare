//! Recover the cell's typed revoked-agent fence without disclosing revocations
//! or burning a group's shared commit budget (docs/guidelines/agents.md A4;
//! docs/guidelines/delivery.md D15–D17).

use openmls::prelude::MlsGroup;

use super::{CommitIntent, groups};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::mls::{self, Change};
use crate::session::{Failure, Session};
use crate::store::{agents, chats, outbox};

pub(in crate::sync) fn remove(group: &MlsGroup, targets: &[String]) -> groups::Built {
    let targets = targets
        .iter()
        .map(|key| unb64url(key).and_then(|key| <[u8; 32]>::try_from(key).ok()))
        .collect::<Option<Vec<_>>>()
        .ok_or(Failure::Policy)?;
    let mut removes = Vec::with_capacity(targets.len());
    for leaf in mls::members(group) {
        let (index, leaf) = leaf?;
        if leaf.kind == Kind::Agent && targets.contains(&leaf.subject_key) {
            removes.push(index);
        }
    }
    if removes.len() > groups::MAX_REFS {
        return Err(Failure::Policy);
    }
    Ok((!removes.is_empty()).then_some((
        Change {
            removes,
            ..Change::default()
        },
        Vec::new(),
    )))
}

pub(in crate::sync) fn needs_roster(session: &Session, seq: i64) -> Result<bool, Failure> {
    let conn = session.store.conn();
    let Some(entry) = outbox::get(conn, seq)? else {
        return Ok(false);
    };
    Ok(agents::revoked_in(conn, &entry.chat_id)?.is_empty())
}

pub(in crate::sync) fn recover(session: &mut Session, seq: i64, now: u64) -> Result<(), Failure> {
    let conn = session.store.conn();
    let Some(entry) = outbox::get(conn, seq)? else {
        return Ok(());
    };
    let chat = chats::by_id(conn, &entry.chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    let epoch = group.epoch().as_u64();
    if entry.epoch.is_some_and(|sent| epoch > sent) {
        return super::rebuild(session, seq);
    }
    let keys = agents::revoked_in(conn, &entry.chat_id)?
        .iter()
        .map(|key| b64url(key))
        .collect();
    let next = widen(entry.intent.ok_or(Failure::State)?, keys);
    super::reset_refused(session, seq, |tx| match next {
        Some(intent) => outbox::continue_commit(tx, seq, &intent),
        None => outbox::park(tx, seq, epoch, now),
    })
}

fn widen(intent: CommitIntent, keys: Vec<String>) -> Option<CommitIntent> {
    let (mut targets, resume) = match intent {
        CommitIntent::RemoveAgents { agents } => (agents, None),
        CommitIntent::ClearRevocations { agents, resume } => (agents, Some(resume)),
        intent if !keys.is_empty() && intent.rebuildable() => (Vec::new(), Some(Box::new(intent))),
        _ => return None,
    };
    let initial = targets.len();
    for key in keys {
        if !targets.contains(&key) {
            targets.push(key);
        }
    }
    if targets.len() == initial || targets.len() > groups::MAX_REFS {
        return None;
    }
    targets.sort_unstable();
    Some(match resume {
        Some(resume) => CommitIntent::ClearRevocations {
            agents: targets,
            resume,
        },
        None => CommitIntent::RemoveAgents { agents: targets },
    })
}
