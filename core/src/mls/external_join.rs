//! An engagement room read from its sealed bundle, and joined by external
//! commit (docs/guidelines/envelopes.md E4, E9; docs/guidelines/keys.md K2,
//! K13; ARCHITECTURE.md D2). OpenMLS checks the GroupInfo's signature
//! against its signer's leaf in the tree and the tree against the GroupInfo;
//! this checks the suite (X-Wing) and every leaf as a Welcome's are checked
//! (K2), and reads the engagement from the authenticated GroupContext. A
//! member admits one such join per room: its authenticated data opens the
//! room's seat, its leaf is a person's, and no one else has taken the seat.

use openmls::prelude::group_info::VerifiableGroupInfo;
use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls_libcrux_crypto::Provider;
use openmls_traits::OpenMlsProvider;

use super::super::commit_leaves::CommitLeaves;
use super::super::{
    EngagementState, Leaf, Mls, MlsError, SUITE, agent_admission, agent_cards, capabilities,
    check_leaf_at, ext, join_config, member_key, members,
};
use super::{Processed, check_commit};
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;

/// An engagement room as its bundle shows it, before this device joins.
pub struct EngagementRoom {
    /// The MLS group id.
    pub id: Vec<u8>,
    /// The epoch of the GroupInfo: the one an external commit ends.
    pub epoch: u64,
    pub engagement: EngagementState,
    /// Every person in the room, by identity key, once each.
    pub people: Vec<[u8; 32]>,
    /// Every agent in the room, by its own key.
    pub agents: Vec<[u8; 32]>,
}

impl Mls {
    /// Checks a bundle's GroupInfo and ratchet tree, with no account and no
    /// group kept: a throwaway provider holds what OpenMLS builds.
    pub(crate) fn engagement_room(
        group_info: &[u8],
        tree: &[u8],
    ) -> Result<EngagementRoom, MlsError> {
        let (info, tree) = parse(group_info, tree)?;
        let provider = Provider::new().map_err(|_| MlsError::Library)?;
        let (public, _) = PublicGroup::from_external(
            provider.crypto(),
            provider.storage(),
            tree,
            info,
            ProposalStore::new(),
        )
        .map_err(|_| MlsError::Message)?;
        room(public.group_context(), public.members())
    }

    /// Joins by an external commit whose authenticated data is `aad` (K13:
    /// the link's secret). The group comes back merged at the next epoch and
    /// unsaved: the caller keeps it once the cell took the commit, and
    /// discards it otherwise. Only a person's device joins this way.
    pub(crate) fn external_join(
        &self,
        group_info: &[u8],
        tree: &[u8],
        aad: &[u8],
    ) -> Result<(MlsGroup, Vec<u8>), MlsError> {
        if self.agent {
            return Err(MlsError::Policy);
        }
        self.check_own_leaf()?;
        let (info, tree) = parse(group_info, tree)?;
        let leaf = LeafNodeParameters::builder()
            .with_capabilities(capabilities())
            .build();
        let (group, bundle) = MlsGroup::external_commit_builder()
            .with_config(join_config())
            .with_ratchet_tree(tree)
            .with_aad(aad.to_vec())
            .build_group(self.provider(), info, self.credential.clone())
            .map_err(|_| MlsError::Message)?
            .leaf_node_parameters(leaf)
            .load_psks(self.provider().storage())
            .map_err(|_| MlsError::Library)?
            .build(
                self.provider().rand(),
                self.provider().crypto(),
                &self.signer,
                |_| true,
            )
            .map_err(|_| MlsError::Library)?
            .finalize(self.provider())
            .map_err(|_| MlsError::Library)?;
        let commit = bundle
            .into_commit()
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        Ok((group, commit))
    }
}

impl Mls {
    /// A member's side of an external commit: merged only when it takes the
    /// room's open seat (K13; docs/guidelines/agents.md A8, A10).
    pub(super) fn admit_external(
        &self,
        group: &mut MlsGroup,
        staged: StagedCommit,
        aad: &[u8],
        now: u64,
    ) -> Result<Processed, MlsError> {
        let joiner = check_join(group, &staged, aad, now)?;
        super::super::hpke_keys::staged_parents(self.provider().crypto(), group, &staged)?;
        let mut evidence = CommitLeaves::from_staged(group, &staged, joiner.subject_key)?;
        evidence.added.push(joiner.subject_key);
        evidence.external = true;
        group
            .merge_staged_commit(self.provider(), staged)
            .map_err(|_| MlsError::Library)?;
        Ok(Processed::Commit {
            committer: member_key(&joiner),
            left: Vec::new(),
            welcomed: false,
            evidence,
        })
    }
}

/// The seat is open and this commit holds it: the room is an engagement
/// not closed, the authenticated data is the 32 bytes whose seat hash the
/// room keeps, the commit brings one person's leaf and nothing else, and
/// no person but the sponsor is in the room yet (one join per room).
fn check_join(
    group: &MlsGroup,
    staged: &StagedCommit,
    aad: &[u8],
    now: u64,
) -> Result<Leaf, MlsError> {
    let engagement = ext::group_state(group)
        .and_then(|state| state.engagement)
        .filter(|engagement| !engagement.closed)
        .ok_or(MlsError::Policy)?;
    let secret = <&[u8; 32]>::try_from(aad).map_err(|_| MlsError::Policy)?;
    let (grant, sponsor) = ext::sponsor_of(&engagement).ok_or(MlsError::Policy)?;
    if b64url(&crate::engagement::seat(secret)) != engagement.seat
        || grant.check_open(now).is_err()
        || staged.group_context().extensions() != group.extensions()
        || staged.add_proposals().next().is_some()
        || staged.remove_proposals().next().is_some()
        || staged.update_proposals().next().is_some()
        || staged
            .queued_proposals()
            .any(|queued| !matches!(queued.proposal(), Proposal::ExternalInit(_)))
    {
        return Err(MlsError::Policy);
    }
    check_commit(staged, now)?;
    let node = staged.update_path_leaf_node().ok_or(MlsError::Policy)?;
    let joiner = check_leaf_at(node.credential(), node.signature_key().as_slice(), now)?;
    if joiner.kind != Kind::Device || joiner.identity == sponsor {
        return Err(MlsError::Policy);
    }
    for member in members(group) {
        let (_, leaf) = member?;
        if leaf.kind == Kind::Device && leaf.identity != sponsor {
            return Err(MlsError::Policy);
        }
    }
    Ok(joiner)
}

/// Whether `bytes` is an external commit: how a seat is taken (K13).
pub fn is_external_commit(bytes: &[u8]) -> bool {
    MlsMessageIn::tls_deserialize_exact(bytes)
        .ok()
        .and_then(|message| message.try_into_protocol_message().ok())
        .is_some_and(|message| {
            matches!(message, ProtocolMessage::PublicMessage(public)
                if matches!(public.sender(), Sender::NewMemberCommit))
        })
}

/// The GroupInfo message and the tree, refused before anything is built
/// unless the room is on Flare's one suite (D2).
fn parse(group_info: &[u8], tree: &[u8]) -> Result<(VerifiableGroupInfo, RatchetTreeIn), MlsError> {
    let message = MlsMessageIn::tls_deserialize_exact(group_info).map_err(|_| MlsError::Message)?;
    let MlsMessageBodyIn::GroupInfo(info) = message.extract() else {
        return Err(MlsError::Message);
    };
    if info.ciphersuite() != SUITE {
        return Err(MlsError::Message);
    }
    let tree = RatchetTreeIn::tls_deserialize_exact(tree).map_err(|_| MlsError::Message)?;
    Ok((info, tree))
}

/// Every leaf signed for its key by its identity and, for an agent, bound
/// to its card in the context (E4, K2); the room must be an engagement's.
fn room(
    context: &GroupContext,
    members: impl Iterator<Item = Member>,
) -> Result<EngagementRoom, MlsError> {
    let extensions = context.extensions();
    let engagement = ext::state_of(extensions)
        .and_then(|state| state.engagement)
        .ok_or(MlsError::Policy)?;
    let cards = agent_cards::Cards::read(extensions)?;
    let now = unix_seconds();
    let mut people = Vec::new();
    let mut agents = Vec::new();
    for member in members {
        let leaf = check_leaf_at(&member.credential, &member.signature_key, now)?;
        agent_admission::member(&cards, &leaf, Some(now))?;
        match leaf.kind {
            Kind::Device if !people.contains(&leaf.identity) => people.push(leaf.identity),
            Kind::Device => {}
            Kind::Agent => agents.push(leaf.subject_key),
        }
    }
    Ok(EngagementRoom {
        id: context.group_id().as_slice().to_vec(),
        epoch: context.epoch().as_u64(),
        engagement,
        people,
        agents,
    })
}

#[cfg(test)]
#[path = "engagement_tests.rs"]
mod tests;
