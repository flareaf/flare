//! Stage and authenticate MLS Welcomes before replacing a stored group
//! (ARCHITECTURE.md D5, §8; docs/guidelines/envelopes.md E2, E4).

use std::collections::BTreeSet;

use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::*;
use openmls_traits::OpenMlsProvider;

use super::super::{
    AGENT_CARDS_CONTEXT, GroupState, Mls, MlsError, TreeBlob, admitted_leaf, check_leaf, ext,
    join_config, policy, quiet,
};
use crate::credential::Kind;

pub(crate) type OrdinaryWelcome = (StagedWelcome, Vec<[u8; 32]>, Option<GroupState>, bool);
type OwnWelcome = (StagedWelcome, Option<BTreeSet<[u8; 32]>>);
#[cfg(test)]
type Joined = (MlsGroup, Vec<[u8; 32]>, Option<GroupState>);

impl Mls {
    pub(crate) fn stage_ordinary_welcome(
        &self,
        bytes: &[u8],
        tree: Option<&[u8]>,
        previous: Option<&MlsGroup>,
    ) -> Result<OrdinaryWelcome, MlsError> {
        let processed = self.open_welcome(bytes)?;
        let reusable = processed
            .own_key_package()
            .is_some_and(|package| package.last_resort());
        let staged = self.stage_welcome(processed, tree, previous, true)?;
        let (me, kind) = if self.agent {
            (
                <[u8; 32]>::try_from(self.credential.signature_key.as_slice())
                    .map_err(|_| MlsError::Leaf)?,
                Kind::Agent,
            )
        } else {
            (self.identity, Kind::Device)
        };
        let (others, state) = ext::validate_welcome(&staged, &me, kind)?;
        let sender = staged.welcome_sender().map_err(|_| MlsError::Message)?;
        // All leaves, including the signer, have passed E4 above. A Welcome
        // adding this agent can only come from a human device of its sponsor.
        let signer = admitted_leaf(sender.credential(), sender.signature_key().as_slice())?;
        if signer.kind != Kind::Device || (self.agent && signer.identity != self.identity) {
            return Err(MlsError::Policy);
        }
        if state.is_none()
            && previous.is_some_and(|old| {
                old.group_id() != staged.group_context().group_id()
                    && (old.extensions().unknown(AGENT_CARDS_CONTEXT).is_some()
                        || staged
                            .group_context()
                            .extensions()
                            .unknown(AGENT_CARDS_CONTEXT)
                            .is_some())
            })
        {
            return Err(MlsError::Policy);
        }
        Ok((staged, others, state, reusable))
    }

    pub(crate) fn stage_own_welcome(
        &self,
        bytes: &[u8],
        tree: Option<&[u8]>,
        binding: Option<&[u8]>,
        previous: Option<&MlsGroup>,
    ) -> Result<OwnWelcome, MlsError> {
        let processed = self.open_welcome(bytes)?;
        let holds = quiet::read(processed.unverified_group_info().extensions())?;
        let staged = self.stage_welcome(processed, tree, previous, false)?;
        policy::check_own_welcome(&staged, &self.identity, binding)?;
        if let Some(holds) = &holds {
            for member in staged.members() {
                let key = <[u8; 32]>::try_from(member.signature_key.as_slice())
                    .map_err(|_| MlsError::Leaf)?;
                if holds.contains(&key) {
                    return Err(MlsError::Policy);
                }
            }
        }
        Ok((staged, holds))
    }

    fn stage_welcome(
        &self,
        processed: ProcessedWelcome,
        tree: Option<&[u8]>,
        previous: Option<&MlsGroup>,
        sibling_fallback: bool,
    ) -> Result<StagedWelcome, MlsError> {
        let info = processed.unverified_group_info();
        let same = previous.filter(|group| group.group_id() == info.group_id());
        let active = previous.filter(|group| group.is_active());
        let own_leaf = if active.is_some() {
            if same.is_none() {
                return Err(MlsError::Policy);
            }
            let package = processed.own_key_package().ok_or(MlsError::Policy)?;
            if package.last_resort() && !sibling_fallback {
                return Err(MlsError::Policy);
            }
            Some((package.leaf_node().clone(), package.last_resort()))
        } else {
            None
        };
        let blob = TreeBlob::read(info.extensions())?;
        let mut builder = JoinBuilder::new(self.provider(), processed);
        if same.is_some() {
            // This only allows staging over the named local group. OpenMLS
            // verifies GroupInfo, its tree and confirmation before we use it.
            builder = builder.replace_old_group();
        }
        match (blob, tree) {
            (Some(blob), Some(bytes)) if blob.len == bytes.len() as u64 => {
                builder = builder.with_ratchet_tree(
                    RatchetTreeIn::tls_deserialize_exact(bytes).map_err(|_| MlsError::Message)?,
                );
            }
            (None, None) => {}
            _ => return Err(MlsError::Message),
        }
        let staged = builder.build().map_err(|_| MlsError::Message)?;
        if same.is_some_and(|group| staged.group_context().epoch() <= group.epoch()) {
            return Err(MlsError::Outdated);
        }
        if let (Some(old), Some((own_leaf, reusable))) = (active, own_leaf.as_ref()) {
            if staged.own_leaf_node() != Some(own_leaf) {
                return Err(MlsError::Policy);
            }
            self.check_replacement_sender(&staged, old, *reusable)?;
        }
        Ok(staged)
    }

    fn check_replacement_sender(
        &self,
        staged: &StagedWelcome,
        previous: &MlsGroup,
        require_sibling: bool,
    ) -> Result<(), MlsError> {
        let sender = staged.welcome_sender().map_err(|_| MlsError::Message)?;
        let key = sender.signature_key().as_slice();
        let signer = check_leaf(sender.credential(), key)?;
        if signer.kind != Kind::Device {
            return Err(MlsError::Policy);
        }
        // An explicitly re-admitting sibling may itself have joined while
        // we were gone. Otherwise trust only a known leaf, not a stranger
        // who signed a tree using the same group id.
        if signer.identity == self.identity {
            return Ok(());
        }
        // A last-resort ticket is reusable. Only a same-account signer
        // can replace an active ordinary chat using one, and only forward.
        if require_sibling {
            return Err(MlsError::Policy);
        }
        let trusted = previous.members().any(|member| {
            member.signature_key.as_slice() == key
                && check_leaf(&member.credential, key)
                    .is_ok_and(|leaf| leaf.identity == signer.identity && leaf.kind == signer.kind)
        });
        if !trusted {
            return Err(MlsError::Policy);
        }
        Ok(())
    }

    /// Only after the caller checks the delivery binding and projected chat.
    /// The caller saves the installation, consumed package and cursor as one.
    pub(crate) fn install_welcome(
        &self,
        staged: StagedWelcome,
        previous: Option<MlsGroup>,
    ) -> Result<MlsGroup, MlsError> {
        if let Some(mut group) = previous {
            group
                .delete(self.provider().storage())
                .map_err(|_| MlsError::Library)?;
        }
        let group = staged
            .into_group(self.provider())
            .map_err(|_| MlsError::Library)?;
        for (_, node) in group.treesync().full_leaves() {
            super::super::agent_admission::public_leaf(node)?;
        }
        super::super::hpke_keys::parents(group.treesync().full_parents().map(|(_, node)| node))?;
        Ok(group)
    }

    fn open_welcome(&self, bytes: &[u8]) -> Result<ProcessedWelcome, MlsError> {
        let message = MlsMessageIn::tls_deserialize_exact(bytes).map_err(|_| MlsError::Message)?;
        let MlsMessageBodyIn::Welcome(welcome) = message.extract() else {
            return Err(MlsError::Message);
        };
        ProcessedWelcome::new_from_welcome(self.provider(), &join_config(), welcome)
            .map_err(|_| MlsError::Message)
    }

    pub(crate) fn welcome_tree_blob(&self, bytes: &[u8]) -> Result<Option<TreeBlob>, MlsError> {
        let opened = self.open_welcome(bytes)?;
        TreeBlob::read(opened.unverified_group_info().extensions())
    }

    #[cfg(test)]
    pub fn join(&self, bytes: &[u8], tree: Option<&[u8]>) -> Result<Joined, MlsError> {
        let (staged, others, state, _) = self.stage_ordinary_welcome(bytes, tree, None)?;
        Ok((self.install_welcome(staged, None)?, others, state))
    }
}
