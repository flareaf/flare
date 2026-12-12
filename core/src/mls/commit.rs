//! One private MLS commit for changes to membership and group state
//! (docs/guidelines/envelopes.md E1, E4; delivery.md D9, D15, D16;
//! backend decision 21; roadmap task 10).

use std::collections::BTreeSet;

use openmls::prelude::tls_codec::{Serialize as _, Size as _};
use openmls::prelude::*;
use openmls::treesync::RatchetTree;

use super::agent_cards::Cards;
use super::ext::{self, GroupState, LeafRefs};
use super::group::check_staged;
use super::tree_blob::TreeBlob;
use super::{
    Mls, MlsError, admitted_leaf, agent_cards, capabilities, check_leaf, legacy, members, policy,
    quiet, supports_agents,
};
use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::credential::Kind;

#[derive(Default)]
pub struct Change {
    pub adds: Vec<(KeyPackage, String)>,
    pub removes: Vec<LeafNodeIndex>,
    /// None keeps the state, except for pruning departed admins and agents.
    pub state: Option<GroupState>,
    /// Private cards for exact new agent leaves, or the one renewed agent.
    pub agent_cards: Vec<Vec<u8>>,
    pub renewal: Option<LeafNodeParameters>,
}

pub struct Commit {
    pub commit: Vec<u8>,
    pub welcome: Option<Vec<u8>>,
    pub removed_refs: Vec<String>,
}

impl Mls {
    /// The cell accepted the pending commit.
    pub fn merge(&self, group: &mut MlsGroup) -> Result<(), MlsError> {
        group
            .merge_pending_commit(self.provider())
            .map_err(|_| MlsError::Library)
    }

    #[cfg(test)]
    pub fn commit(&self, group: &mut MlsGroup, change: &Change) -> Result<Commit, MlsError> {
        self.commit_with_tree(group, change, None, None)
    }

    /// Stage one commit, returning no wire bytes until it has passed the
    /// same checks that a receiving member applies. The caller merges only
    /// after the cell accepts the commit.
    pub(crate) fn commit_with_tree(
        &self,
        group: &mut MlsGroup,
        change: &Change,
        tree: Option<&TreeBlob>,
        held: Option<&BTreeSet<[u8; 32]>>,
    ) -> Result<Commit, MlsError> {
        self.commit_change(group, change, tree, None, held)
    }

    /// Install the authenticated delivery references without changing
    /// membership or turning a direct into a named group.
    pub(crate) fn commit_legacy_refs(
        &self,
        group: &mut MlsGroup,
        refs: &LeafRefs,
    ) -> Result<Commit, MlsError> {
        self.commit_change(group, &Change::default(), None, Some(refs), None)
    }

    fn commit_change(
        &self,
        group: &mut MlsGroup,
        change: &Change,
        tree: Option<&TreeBlob>,
        legacy_refs: Option<&LeafRefs>,
        held: Option<&BTreeSet<[u8; 32]>>,
    ) -> Result<Commit, MlsError> {
        if change.renewal.is_none() {
            self.check_own_leaf()?;
        }
        if !group.is_active() || group.pending_commit().is_some() {
            return Err(MlsError::Library);
        }
        if change.renewal.is_some()
            && (!self.agent
                || !change.adds.is_empty()
                || !change.removes.is_empty()
                || change.state.is_some())
        {
            return Err(MlsError::Policy);
        }
        let (extensions, removed_refs) = if let Some(refs) = legacy_refs {
            (Some(legacy::bootstrap_extensions(group, refs)?), Vec::new())
        } else {
            next_context(group, change)?
        };
        let self_update = change.renewal.is_some()
            || (extensions.is_none() && change.adds.is_empty() && change.removes.is_empty());
        let refresh_caps = self_update
            && (legacy::legacy_needs_update(group)
                || group
                    .own_leaf_node()
                    .is_some_and(|leaf| !supports_agents(leaf))
                || (held.is_some() && quiet::needs_update(group)));
        let mut inline = Vec::new();
        let mut referenced = Vec::new();
        for index in &change.removes {
            let mut reference = None;
            for queued in group.pending_proposals().filter(|queued| {
                queued.proposal_or_ref_type() == ProposalOrRefType::Reference
                    && matches!(queued.proposal(), Proposal::Remove(remove) if remove.removed() == *index)
            }) {
                if policy::is_self_remove(group, queued.sender(), *index)? {
                    reference = Some(queued.proposal_reference_ref().clone());
                    break;
                }
            }
            if let Some(reference) = reference {
                referenced.push(reference);
                continue;
            }
            inline.push(*index);
        }
        // OpenMLS seals to these keys in `build` below (RUSTSEC-2026-0331).
        for (package, _) in &change.adds {
            super::hpke_keys::package(package)?;
        }
        super::hpke_keys::held(group, &change.removes)?;
        let builder = group
            .commit_builder()
            .force_self_update(self_update)
            .consume_proposal_store(!referenced.is_empty())
            .propose_adds(change.adds.iter().map(|(key, _)| key.clone()))
            .propose_removals(inline);
        let builder = if let Some(renewal) = &change.renewal {
            builder.leaf_node_parameters(renewal.clone())
        } else if refresh_caps {
            builder.leaf_node_parameters(
                LeafNodeParameters::builder()
                    .with_capabilities(capabilities())
                    .build(),
            )
        } else {
            builder
        };
        let builder = if let Some(extensions) = extensions {
            builder
                .propose_group_context_extensions(extensions)
                .map_err(|_| MlsError::Library)?
        } else {
            builder
        };
        let provider = self.provider();
        let builder = builder
            .load_psks(provider.storage())
            .map_err(|_| MlsError::Library)?;
        let snapshot = held
            .filter(|_| !change.adds.is_empty())
            .map(quiet::extension);
        let blob = tree.map(TreeBlob::extension).transpose()?;
        let builder = if snapshot.is_some() || blob.is_some() {
            builder
                .use_ratchet_tree_extension(blob.is_none())
                .create_group_info_with_extensions(snapshot.into_iter().chain(blob))
                .map_err(|_| MlsError::Library)?
        } else {
            builder
        };
        let bundle = builder
            .build(provider.rand(), provider.crypto(), &self.signer, |queued| {
                queued.proposal_or_ref_type() == ProposalOrRefType::Proposal
                    || referenced.contains(queued.proposal_reference_ref())
            })
            .map_err(|_| MlsError::Library)?
            .stage_commit(provider)
            .map_err(|_| MlsError::Library)?;
        let result = (|| {
            let staged = group.pending_commit().ok_or(MlsError::Library)?;
            let index = group.own_leaf_index();
            let old = group.own_leaf_node().ok_or(MlsError::Leaf)?;
            let sender = admitted_leaf(old.credential(), self.credential.signature_key.as_slice())?;
            // engagement/close.rs decided this device may close (A10).
            check_staged(
                group,
                index,
                &sender,
                staged,
                unix_seconds(),
                (legacy_refs, true),
            )?;
            let (commit, welcome, _) = bundle.into_messages();
            let commit = commit
                .tls_serialize_detached()
                .map_err(|_| MlsError::Library)?;
            let welcome = welcome
                .map(|welcome| {
                    welcome
                        .tls_serialize_detached()
                        .map_err(|_| MlsError::Library)
                })
                .transpose()?;
            Ok(Commit {
                commit,
                welcome,
                removed_refs,
            })
        })();
        if result.is_err() {
            group
                .clear_pending_commit(provider.storage())
                .map_err(|_| MlsError::Library)?;
        }
        result
    }

    fn staged_tree(&self, group: &MlsGroup) -> Result<RatchetTree, MlsError> {
        group
            .pending_commit()
            .ok_or(MlsError::Library)?
            .export_ratchet_tree(self.provider().crypto(), group.export_ratchet_tree())
            .map_err(|_| MlsError::Library)?
            .ok_or(MlsError::Library)
    }

    pub(crate) fn pending_tree_len(&self, group: &MlsGroup) -> Result<u64, MlsError> {
        Ok(self.staged_tree(group)?.tls_serialized_len() as u64)
    }

    pub(crate) fn pending_tree(&self, group: &MlsGroup) -> Result<Vec<u8>, MlsError> {
        self.staged_tree(group)?
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)
    }
}

type NextContext = (Option<Extensions<GroupContext>>, Vec<String>);

fn next_context(group: &MlsGroup, change: &Change) -> Result<NextContext, MlsError> {
    if change.adds.is_empty()
        && change.removes.is_empty()
        && change.state.is_none()
        && change.agent_cards.is_empty()
        && change.renewal.is_none()
    {
        return Ok((None, Vec::new()));
    }
    if change.renewal.is_some() {
        let [card] = change.agent_cards.as_slice() else {
            return Err(MlsError::Leaf);
        };
        let node = group.own_leaf_node().ok_or(MlsError::Leaf)?;
        let key = node
            .signature_key()
            .as_slice()
            .try_into()
            .map_err(|_| MlsError::Leaf)?;
        let mut cards = Cards::read(group.extensions())?;
        cards.renew(key, card.clone())?;
        let registry = cards.extension()?.ok_or(MlsError::Leaf)?;
        let extensions = group
            .extensions()
            .iter()
            .filter(|extension| {
                extension.extension_type() != ExtensionType::Unknown(agent_cards::CONTEXT)
            })
            .cloned()
            .chain([registry])
            .collect();
        let extensions = Extensions::from_vec(extensions).map_err(|_| MlsError::Policy)?;
        return Ok((Some(extensions), Vec::new()));
    }
    let Some(mut context) = ext::read(group.extensions())? else {
        if change.state.is_some() || !change.agent_cards.is_empty() {
            return Err(MlsError::Policy);
        }
        return Ok((None, Vec::new()));
    };
    let mut cards = Cards::read(group.extensions())?;
    let mut removed_refs = Vec::with_capacity(change.removes.len());
    for index in &change.removes {
        let member = group.member_at(*index).ok_or(MlsError::Policy)?;
        let key = b64url(&member.signature_key);
        removed_refs.push(context.refs.0.remove(&key).ok_or(MlsError::Policy)?);
        cards.remove(
            member
                .signature_key
                .as_slice()
                .try_into()
                .map_err(|_| MlsError::Leaf)?,
        );
    }
    for (package, reference) in &change.adds {
        let key = b64url(package.leaf_node().signature_key().as_slice());
        if context.refs.0.insert(key, reference.clone()).is_some() {
            return Err(MlsError::Policy);
        }
    }
    for card in &change.agent_cards {
        cards.insert(card.clone())?;
    }
    if change.state.is_some() && context.state.is_none() {
        return Err(MlsError::Policy);
    }
    if let Some(state) = context
        .state
        .as_mut()
        .filter(|_| change.state.is_none() && !change.removes.is_empty())
    {
        prune_permissions(state, group, change)?;
    }
    let state = change.state.as_ref().or(context.state.as_ref());
    let cards = cards.extension()?;
    if cards.is_some()
        && (group
            .treesync()
            .full_leaves()
            .any(|(index, leaf)| !change.removes.contains(&index) && !supports_agents(leaf))
            || change
                .adds
                .iter()
                .any(|(package, _)| !supports_agents(package.leaf_node())))
    {
        return Err(MlsError::Outdated);
    }
    Ok((
        Some(ext::extensions_with_cards(state, &context.refs, cards)?),
        removed_refs,
    ))
}

fn prune_permissions(
    state: &mut GroupState,
    group: &MlsGroup,
    change: &Change,
) -> Result<(), MlsError> {
    if state.admins.is_empty() && state.posting_agents.is_empty() {
        return Ok(());
    }
    let mut people = Vec::new();
    let mut agents = Vec::new();
    let mut record = |leaf: super::Leaf| match leaf.kind {
        Kind::Device if !state.admins.is_empty() => people.push(b64url(&leaf.identity)),
        Kind::Agent if !state.posting_agents.is_empty() => agents.push(b64url(&leaf.subject_key)),
        _ => (),
    };
    for entry in members(group) {
        let (index, leaf) = entry?;
        if !change.removes.contains(&index) {
            record(leaf);
        }
    }
    for (package, _) in &change.adds {
        let leaf = package.leaf_node();
        record(check_leaf(
            leaf.credential(),
            leaf.signature_key().as_slice(),
        )?);
    }
    state.admins.retain(|admin| people.contains(admin));
    state.posting_agents.retain(|agent| agents.contains(agent));
    Ok(())
}
