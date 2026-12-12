//! MLS group creation and epoch changes (docs/guidelines/
//! delivery.md D9, D15, D16; docs/guidelines/envelopes.md E1, E4).

use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls_traits::OpenMlsProvider;

#[path = "external_join.rs"]
mod external_join;
#[path = "group_welcome.rs"]
mod welcome;
pub use external_join::{EngagementRoom, is_external_commit};

use super::commit_leaves::CommitLeaves;
use super::{
    AgentProposal, GroupState, Leaf, Mls, MlsError, TOKEN_LABEL, agent_admission,
    application_sender, check_leaf, check_leaf_at, create_config, ext, member_key, policy,
    scoped_agents,
};
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;

/// What one item from the mailbox turned out to be for a group.
pub enum Processed {
    /// An application message and its authenticated sender at the message's epoch.
    Application {
        bytes: Vec<u8>,
        sender: [u8; 32],
        subject_key: [u8; 32],
        epoch: u64,
        kind: Kind,
        /// Current epoch only. Older applications need the retained policy.
        may_post: bool,
    },
    /// The echo of this device's own message.
    OwnMessage,
    /// OpenMLS recognized this device's pending commit; not merged here.
    OwnCommit,
    /// A commit, checked and merged.
    Commit {
        committer: [u8; 32],
        left: Vec<[u8; 32]>,
        welcomed: bool,
        evidence: CommitLeaves,
    },
    /// A commit that removed this device, merged: the group is inactive.
    Removed { evidence: CommitLeaves },
    /// A sponsor asked to admit this exact agent; never kept in the MLS store.
    AgentProposed(AgentProposal),
    /// A proposal; only an authenticated self-removal goes into the MLS store.
    Proposal {
        self_remove: bool,
        repeated: bool,
        sender: [u8; 32],
    },
    /// The echo of a commit this device already merged: nothing to do.
    Stale,
}

enum FramePolicy<'a> {
    /// The delivery references to install, if any, and whether this device
    /// holds both sides of an engagement done (A10).
    Normal(Option<&'a ext::LeafRefs>, bool),
    Own,
}

impl Mls {
    pub fn create_group(
        &self,
        state: Option<&GroupState>,
        own_ref: &str,
    ) -> Result<MlsGroup, MlsError> {
        if self.agent
            || !ext::valid_ref(own_ref)
            || state.is_some_and(|state| !state.posting_agents.is_empty())
        {
            return Err(MlsError::Policy);
        }
        let mut refs = ext::LeafRefs::default();
        refs.0.insert(
            b64url(self.credential.signature_key.as_slice()),
            own_ref.to_owned(),
        );
        let extensions = ext::extensions(state, &refs)?;
        MlsGroup::new(
            self.provider(),
            &self.signer,
            &create_config(extensions),
            self.credential.clone(),
        )
        .map_err(|_| MlsError::Library)
    }

    pub fn load_group(&self, id: &[u8]) -> Result<Option<MlsGroup>, MlsError> {
        MlsGroup::load(self.provider().storage(), &GroupId::from_slice(id))
            .map_err(|_| MlsError::Library)
    }

    /// The delivery token of the group's current epoch.
    pub fn token(&self, group: &MlsGroup) -> Result<Vec<u8>, MlsError> {
        group
            .export_secret(self.provider().crypto(), TOKEN_LABEL, &[], 32)
            .map_err(|_| MlsError::Library)
    }

    /// The token of the epoch the pending commit begins.
    pub fn next_token(&self, group: &MlsGroup) -> Result<Vec<u8>, MlsError> {
        group
            .pending_commit()
            .ok_or(MlsError::Library)?
            .export_secret(self.provider().crypto(), TOKEN_LABEL, &[], 32)
            .map_err(|_| MlsError::Library)
    }

    pub(super) fn check_own_leaf(&self) -> Result<(), MlsError> {
        check_leaf(
            &self.credential.credential,
            self.credential.signature_key.as_slice(),
        )?;
        Ok(())
    }

    /// Encrypts one application message for the group's current epoch.
    pub fn encrypt(&self, group: &mut MlsGroup, bytes: &[u8]) -> Result<Vec<u8>, MlsError> {
        self.check_own_leaf()?;
        if self.agent {
            let node = group.own_leaf_node().ok_or(MlsError::Leaf)?;
            let now = unix_seconds();
            let leaf = check_leaf_at(
                node.credential(),
                self.credential.signature_key.as_slice(),
                now,
            )?;
            if leaf.kind != Kind::Agent {
                return Err(MlsError::Leaf);
            }
            agent_admission::sender(group, &leaf, now)?;
        }
        group
            .create_message(self.provider(), &self.signer, bytes)
            .map_err(|_| MlsError::Library)?
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)
    }

    /// Processes one commit or message from the mailbox.
    #[cfg(test)]
    pub fn process(&self, group: &mut MlsGroup, bytes: &[u8]) -> Result<Processed, MlsError> {
        self.process_with_legacy_refs(group, bytes, None, false)
    }

    /// A peer may install delivery references only if both were already
    /// authenticated locally. The check happens before the staged merge.
    /// `both_done`: this device holds both sides of the room's engagement
    /// done, which lets any person close it (A10).
    pub(crate) fn process_with_legacy_refs(
        &self,
        group: &mut MlsGroup,
        bytes: &[u8],
        legacy_refs: Option<&ext::LeafRefs>,
        both_done: bool,
    ) -> Result<Processed, MlsError> {
        let policy = FramePolicy::Normal(legacy_refs, both_done);
        self.process_frame(group, bytes, unix_seconds(), policy)
    }

    pub(crate) fn process_own(
        &self,
        group: &mut MlsGroup,
        bytes: &[u8],
    ) -> Result<Processed, MlsError> {
        self.process_frame(group, bytes, unix_seconds(), FramePolicy::Own)
    }

    #[cfg(test)]
    pub(super) fn process_at(
        &self,
        group: &mut MlsGroup,
        bytes: &[u8],
        now: u64,
        legacy_refs: Option<&ext::LeafRefs>,
    ) -> Result<Processed, MlsError> {
        self.process_frame(group, bytes, now, FramePolicy::Normal(legacy_refs, false))
    }

    fn process_frame(
        &self,
        group: &mut MlsGroup,
        bytes: &[u8],
        now: u64,
        policy: FramePolicy<'_>,
    ) -> Result<Processed, MlsError> {
        let own = matches!(policy, FramePolicy::Own);
        let message = MlsMessageIn::tls_deserialize_exact(bytes)
            .map_err(|_| MlsError::Message)?
            .try_into_protocol_message()
            .map_err(|_| MlsError::Message)?;
        let epoch = message.epoch();
        let content_type = message.content_type();
        let processed = match group.process_message(self.provider(), message) {
            Ok(processed) => processed,
            // A commit from an epoch this device has left is the echo of
            Err(_) if content_type == ContentType::Commit && epoch < group.epoch() => {
                return Ok(Processed::Stale);
            }
            Err(_) => return Err(MlsError::Message),
        };
        if let (Sender::NewMemberCommit, ProcessedMessageContent::StagedCommitMessage(_)) =
            (processed.sender(), processed.content())
        {
            // Only an engagement's seat is taken this way (K13).
            if own {
                return Err(MlsError::Policy);
            }
            let aad = processed.aad().to_vec();
            let ProcessedMessageContent::StagedCommitMessage(staged) = processed.into_content()
            else {
                return Err(MlsError::Message);
            };
            return self.admit_external(group, *staged, &aad, now);
        }
        let sender = match processed.content() {
            ProcessedMessageContent::ApplicationMessage(_) => {
                let Sender::Member(index) = processed.sender() else {
                    return Err(MlsError::Leaf);
                };
                Some((
                    *index,
                    application_sender(processed.credential(), now, own)?,
                ))
            }
            ProcessedMessageContent::StagedCommitMessage(_) => Some(policy::sender_leaf(
                group,
                processed.sender(),
                processed.credential(),
                own.then_some(now),
            )?),
            ProcessedMessageContent::ProposalMessage(_) => Some(policy::sender_leaf(
                group,
                processed.sender(),
                processed.credential(),
                Some(now),
            )?),
            _ => None,
        };
        if own && let Some((_, leaf)) = &sender {
            policy::require_own(&self.identity, leaf)?;
        } else if epoch == group.epoch()
            && content_type != ContentType::Commit
            && let Some((_, leaf)) = &sender
        {
            agent_admission::sender(group, leaf, now)?;
        }
        match processed.into_content() {
            ProcessedMessageContent::ApplicationMessage(message) => {
                let (_, leaf) = sender.ok_or(MlsError::Leaf)?;
                let sender = member_key(&leaf);
                Ok(Processed::Application {
                    bytes: message.into_bytes(),
                    sender,
                    subject_key: leaf.subject_key,
                    epoch: epoch.as_u64(),
                    kind: leaf.kind,
                    may_post: !own
                        && epoch == group.epoch()
                        && ext::group_state(group)
                            .is_none_or(|state| state.may_post_as(&sender, leaf.kind)),
                })
            }
            ProcessedMessageContent::StagedCommitMessage(staged) => {
                let (index, leaf) = sender.ok_or(MlsError::Leaf)?;
                match policy {
                    FramePolicy::Own => policy::check_own(self, group, index, &staged, now)?,
                    FramePolicy::Normal(legacy_refs, done) => {
                        check_staged(group, index, &leaf, &staged, now, (legacy_refs, done))?;
                    }
                }
                super::hpke_keys::staged_parents(self.provider().crypto(), group, &staged)?;
                let removed = staged.self_removed();
                let welcomed = !own && staged.add_proposals().next().is_some();
                let left = if removed || own {
                    Vec::new()
                } else {
                    super::voluntary(group, &staged)?
                };
                let evidence = CommitLeaves::from_staged(group, &staged, leaf.subject_key)?;
                group
                    .merge_staged_commit(self.provider(), *staged)
                    .map_err(|_| MlsError::Library)?;
                if removed {
                    // OpenMLS stages no tree for us; check the one it kept (E4).
                    super::hpke_keys::held(group, &[])?;
                }
                Ok(if removed {
                    Processed::Removed { evidence }
                } else {
                    Processed::Commit {
                        committer: member_key(&leaf),
                        left,
                        welcomed,
                        evidence,
                    }
                })
            }
            ProcessedMessageContent::ProposalMessage(proposal) => {
                let (_, leaf) = sender.ok_or(MlsError::Leaf)?;
                if let Proposal::Add(add) = proposal.proposal() {
                    if own || epoch != group.epoch() {
                        return Err(MlsError::Policy);
                    }
                    if let Some(binding) =
                        scoped_agents::proposal(group, &leaf, add.key_package(), now)?
                    {
                        return Ok(Processed::AgentProposed(binding));
                    }
                }
                let sender = member_key(&leaf);
                let mut self_remove = false;
                let mut repeated = false;
                if let Proposal::Remove(remove) = proposal.proposal() {
                    let target = remove.removed();
                    self_remove = policy::is_self_remove(group, proposal.sender(), target)?;
                    if self_remove {
                        repeated = group.pending_proposals().any(|held| {
                            matches!(held.proposal(), Proposal::Remove(old) if old.removed() == target)
                        });
                        if !repeated {
                            group
                                .store_pending_proposal(self.provider().storage(), *proposal)
                                .map_err(|_| MlsError::Library)?;
                        }
                    }
                }
                Ok(Processed::Proposal {
                    self_remove,
                    repeated,
                    sender,
                })
            }
            ProcessedMessageContent::OwnPrivateMessage => Ok(Processed::OwnMessage),
            ProcessedMessageContent::OwnPendingCommit => Ok(Processed::OwnCommit),
            ProcessedMessageContent::ExternalJoinProposalMessage(_) => Ok(Processed::Stale),
        }
    }
}

/// The only staged-commit exception to a live sender is a verified agent
/// self-renewal. OpenMLS has authenticated the frame against the old tree.
/// `known` is the delivery references to install and whether both sides of
/// the room's engagement are done (ext::check_lifecycle).
pub(super) fn check_staged(
    group: &MlsGroup,
    index: LeafNodeIndex,
    sender: &Leaf,
    staged: &StagedCommit,
    now: u64,
    (legacy_refs, both_done): (Option<&ext::LeafRefs>, bool),
) -> Result<(), MlsError> {
    check_commit(staged, now)?;
    if agent_admission::renewal(group, index, sender, staged, now)? {
        return Ok(());
    }
    if sender.not_after.is_some_and(|end| end <= now) {
        return Err(MlsError::Leaf);
    }
    agent_admission::sender(group, sender, now)?;
    policy::check(group, index, staged, legacy_refs)?;
    ext::check_lifecycle(group, sender, staged, both_done, now)?;
    agent_admission::transition(group, index, staged, now)
}

/// Every leaf a commit brings in or changes is checked like any other (K2).
pub(super) fn check_commit(staged: &StagedCommit, now: u64) -> Result<(), MlsError> {
    for add in staged.add_proposals() {
        let package = add.add_proposal().key_package();
        scoped_agents::public_package(package)?;
        let leaf = package.leaf_node();
        check_leaf_at(leaf.credential(), leaf.signature_key().as_slice(), now)?;
    }
    for update in staged.update_proposals() {
        let leaf = update.update_proposal().leaf_node();
        agent_admission::public_leaf(leaf)?;
        check_leaf_at(leaf.credential(), leaf.signature_key().as_slice(), now)?;
    }
    if let Some(leaf) = staged.update_path_leaf_node() {
        agent_admission::public_leaf(leaf)?;
        check_leaf_at(leaf.credential(), leaf.signature_key().as_slice(), now)?;
    }
    Ok(())
}
