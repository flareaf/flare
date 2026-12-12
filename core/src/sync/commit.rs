//! Why a commit was queued, and how to make it now or after a lost race
//! (docs/guidelines/delivery.md D9, D15–D17; roadmap task 03).

mod queue;
pub(super) mod revocations;
mod wire;

pub(crate) use queue::queue;

use wire::encode;

use crate::agents::chat::{AgentPackage, build_admission, recheck_admission};
use openmls::prelude::{KeyPackage, MlsGroup};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::groups::{build as groups, claim::AddedPackage};
use crate::mls::{self, Change, TreeBlob};
use crate::outcome::GroupSettings;
use crate::session::{Failure, Session};
use crate::store::{chats, outbox, outbox_trees};

/// The intent kept beside the bytes. Create spends claimed packages at
/// epoch zero, when no other device can commit, so it is never rebuilt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CommitIntent {
    Create,
    Update,
    UpgradeDirect,
    Add {
        key_packages: Vec<AddedPackage>,
    },
    Readmit {
        package: AddedPackage,
        subject: String,
        marker: u64,
    },
    Remove {
        members: Vec<String>,
    },
    RemoveLeaves {
        leaves: Vec<String>,
    },
    AdmitAgent {
        agent_id: String,
        packages: Vec<AgentPackage>,
    },
    AddAgent {
        agent_id: String,
        package: AgentPackage,
        card: Vec<u8>,
    },
    RemoveAgents {
        agents: Vec<String>,
    },
    ClearRevocations {
        agents: Vec<String>,
        resume: Box<CommitIntent>,
    },
    MaintainLeaves {
        leaves: Vec<String>,
    },
    Leave {
        member: String,
    },
    Settings {
        state: GroupSettings,
    },
    /// Close an engagement room: `closed` set, its agent removed (A10).
    CloseEngagement,
}

impl CommitIntent {
    pub(super) fn admits_devices(&self) -> bool {
        matches!(self, Self::Add { .. } | Self::Readmit { .. })
    }

    pub(super) fn checks_admission(&self) -> bool {
        self.admits_devices() || matches!(self, Self::AdmitAgent { .. } | Self::AddAgent { .. })
    }

    pub(super) fn check_pending_admission(
        &self,
        session: &Session,
        chat: &chats::Chat,
        group: &MlsGroup,
    ) -> Result<(), Failure> {
        match self {
            Self::AdmitAgent { agent_id, packages } => {
                recheck_admission(session, chat, group, agent_id, packages)
            }
            Self::AddAgent {
                agent_id,
                package,
                card,
            } => crate::agents::add::recheck(session, chat, group, agent_id, package, card),
            _ => groups::recheck_staged_add(session, chat, group, self),
        }
    }

    pub(super) fn fail_proposed_add(
        &self,
        tx: &rusqlite::Connection,
        chat_id: &str,
    ) -> Result<bool, crate::store::StoreError> {
        match self {
            Self::AddAgent { package, card, .. } => {
                crate::store::agent_votes::fail_add(tx, chat_id, package, card)
            }
            Self::ClearRevocations { resume, .. } => resume.fail_proposed_add(tx, chat_id),
            _ => Ok(false),
        }
    }

    pub(super) fn rebuildable(&self) -> bool {
        !matches!(self, Self::Create)
    }

    pub(super) fn build_for<'a>(&'a self, chat: &'a chats::Chat) -> Option<BuildIntent<'a>> {
        self.rebuildable()
            .then_some(BuildIntent::Queued(self, chat))
    }
}

pub(crate) enum BuildIntent<'a> {
    Create(Vec<(KeyPackage, String)>),
    Queued(&'a CommitIntent, &'a chats::Chat),
}

pub(crate) struct Built {
    pub token: Vec<u8>,
    pub body: Vec<u8>,
    pub epoch: u64,
}

pub(super) enum TreeMode<'a> {
    Inline(usize),
    Blob(&'a TreeBlob),
}

pub(super) struct TreePlan {
    pub token: Vec<u8>,
    pub len: u64,
    pub epoch: u64,
}

pub(super) enum BuiltCommit {
    Empty,
    Ready(Built),
    NeedsTree(TreePlan),
}

/// One writer for the wire body, including the initial invite. `None`
/// leaves no commit when the current group already satisfies the intent.
pub(crate) fn build(
    session: &mut Session,
    group: &mut MlsGroup,
    intent: BuildIntent<'_>,
) -> Result<Option<Built>, Failure> {
    match build_sized(session, group, intent, TreeMode::Inline(usize::MAX))? {
        BuiltCommit::Ready(built) => Ok(Some(built)),
        BuiltCommit::Empty => Ok(None),
        BuiltCommit::NeedsTree(_) => Err(Failure::State),
    }
}

pub(super) fn build_sized(
    session: &mut Session,
    group: &mut MlsGroup,
    intent: BuildIntent<'_>,
    mode: TreeMode<'_>,
) -> Result<BuiltCommit, Failure> {
    super::stage(session, |session| {
        let token = session.mls.token(group)?;
        let epoch = group.epoch().as_u64();
        let internal = matches!(&intent, BuildIntent::Queued(_, chat) if chat.internal);
        let (change, refs) = match intent {
            BuildIntent::Create(adds) => {
                let refs = adds
                    .iter()
                    .map(|(_, reference)| reference.clone())
                    .collect();
                (
                    Change {
                        adds,
                        ..Change::default()
                    },
                    refs,
                )
            }
            BuildIntent::Queued(intent, chat) => {
                let change = match intent {
                    CommitIntent::Create => return Err(Failure::State),
                    CommitIntent::Update => crate::agent_account::renewal::change(session, group)?
                        .map(|change| (change, Vec::new())),
                    CommitIntent::UpgradeDirect => {
                        if !mls::is_legacy(group)? || !mls::legacy_ready(group) {
                            return Ok(BuiltCommit::Empty);
                        }
                        let Some(refs) = crate::groups::legacy::agreed_refs(session, chat, group)?
                        else {
                            return Ok(BuiltCommit::Empty);
                        };
                        let built = session.mls.commit_legacy_refs(group, &refs)?;
                        return encode(session, group, built, Vec::new(), token, epoch);
                    }
                    CommitIntent::Add { key_packages } => {
                        groups::add(session, chat, group, key_packages, intent)?
                    }
                    CommitIntent::Readmit { package, .. } => {
                        groups::add(session, chat, group, std::slice::from_ref(package), intent)?
                    }
                    CommitIntent::Remove { members } => {
                        groups::remove(session, chat, group, members)?
                    }
                    CommitIntent::RemoveLeaves { leaves } => {
                        groups::remove_own_leaves(session, group, leaves)?
                    }
                    CommitIntent::AdmitAgent { agent_id, packages } => {
                        build_admission(session, chat, group, agent_id, packages)?
                    }
                    CommitIntent::AddAgent {
                        agent_id,
                        package,
                        card,
                    } => crate::agents::add::admission(
                        session, chat, group, agent_id, package, card,
                    )?,
                    CommitIntent::RemoveAgents { agents }
                    | CommitIntent::ClearRevocations { agents, .. } => {
                        revocations::remove(group, agents)?
                    }
                    CommitIntent::MaintainLeaves { leaves } => {
                        crate::device_book::maintenance::build_removals(
                            session, chat, group, leaves,
                        )?
                    }
                    CommitIntent::Leave { member } => groups::leave(session, chat, group, member)?,
                    CommitIntent::Settings { state } => {
                        groups::settings(session, chat, group, state)?
                    }
                    CommitIntent::CloseEngagement => {
                        crate::engagement::close_change(group)?.map(|change| (change, Vec::new()))
                    }
                };
                let Some(change) = change else {
                    return Ok(BuiltCommit::Empty);
                };
                change
            }
        };
        let blob = match mode {
            TreeMode::Inline(_) => None,
            TreeMode::Blob(tree) => Some(tree),
        };
        let held = if internal && !change.adds.is_empty() {
            let mut keys = crate::store::leaves::snapshot(session.store.conn())?;
            for member in group.members() {
                if let Ok(key) = <&[u8; 32]>::try_from(member.signature_key.as_slice()) {
                    keys.remove(key);
                }
            }
            for (package, _) in &change.adds {
                let key = package.leaf_node().signature_key().as_slice();
                keys.remove(<&[u8; 32]>::try_from(key).map_err(|_| Failure::Mls)?);
            }
            keys
        } else {
            BTreeSet::new()
        };
        let built =
            session
                .mls
                .commit_with_tree(group, &change, blob, internal.then_some(&held))?;
        if let TreeMode::Inline(limit) = mode
            && built
                .welcome
                .as_ref()
                .is_some_and(|welcome| welcome.len() > limit)
        {
            let len = session.mls.pending_tree_len(group)?;
            if len == 0 || len > crate::mls::tree_blob::MAX_TREE {
                return Err(Failure::State);
            }
            // The measured build was not sent. Only the one naming the
            // reserved tree can become the durable pending commit.
            session.mls.rollback()?;
            return Ok(BuiltCommit::NeedsTree(TreePlan { token, len, epoch }));
        }
        encode(session, group, built, refs, token, epoch)
    })
}

/// The old bytes were refused. The winner has already had a chance to
/// merge; even if it did not, drop our old pending commit before rebuilding.
pub(super) fn rebuild(session: &mut Session, seq: i64) -> Result<(), Failure> {
    reset_refused(session, seq, |tx| outbox::unseal(tx, seq))
}

fn reset_refused(
    session: &mut Session,
    seq: i64,
    done: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), crate::store::StoreError>,
) -> Result<(), Failure> {
    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok(());
    };
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    if !entry.intent.as_ref().is_some_and(CommitIntent::rebuildable) {
        return Err(Failure::State);
    }
    let mut group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    super::stage(session, |session| {
        group
            .clear_pending_commit(session.mls.storage())
            .map_err(|_| Failure::Mls)
    })?;
    session.save(|tx| {
        outbox_trees::remove(tx, seq)?;
        done(tx)
    })
}

/// A stale bearer proves neither result for the earlier submission. Only a
/// verified newer MLS epoch, after draining ordered echoes, proves it lost.
pub(super) fn reconcile(session: &mut Session, seq: i64, retry_now: u64) -> Result<bool, Failure> {
    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok(true);
    };
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    if entry
        .epoch
        .is_some_and(|epoch| group.epoch().as_u64() > epoch)
        && entry.remade < super::settle::MAX_REMAKES
        && entry.intent.as_ref().is_some_and(CommitIntent::rebuildable)
    {
        rebuild(session, seq)?;
        return Ok(true);
    }
    // Don't make different bytes without proof. A delayed mailbox item can
    // still settle this commit or make its state catch up later.
    session.save(|tx| outbox::wait(tx, seq, retry_now, 31))?;
    Ok(false)
}
