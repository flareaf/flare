//! An engagement room's state, inside the encrypted GroupContext with the
//! rest of `GroupState` (docs/guidelines/envelopes.md E4, E8, E9;
//! docs/guidelines/agents.md A8, A10; docs/guidelines/keys.md K13). It
//! never changes once the room exists, except `closed` from false to true.
//! The room is made under the group id its grant names, and its GroupInfo
//! and ratchet tree are what the sealed bundle carries. Every member checks
//! each commit in the room against these rules (`check_lifecycle`).

use std::collections::BTreeSet;

use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::{GroupId, MlsGroup, StagedCommit};
use openmls_traits::OpenMlsProvider;
use serde::{Deserialize, Serialize};

use super::super::{Leaf, Mls, MlsError, create_config, members};
use super::{GroupState, LeafRefs, extensions, state_of, valid_ref};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::engagement::{Grant, verify_grant};

/// How far a member's clock may trail the closer's when the grant ends.
const SKEW: u64 = 600;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngagementState {
    /// The sponsor-signed grant's wire, base64url (A8).
    pub grant: String,
    /// SHA-256 of the seat domain and the link's secret, base64url (K13).
    pub seat: String,
    /// SHA-256 of the lander's wire, base64url (E8).
    pub lander_digest: String,
    /// Once true, the grant admits nothing and the room is read-only (A10).
    pub closed: bool,
}

impl Mls {
    /// An engagement room at epoch zero under `id`, the group its grant
    /// names. Only a person's device makes one.
    pub(crate) fn create_engagement_room(
        &self,
        id: &[u8],
        state: &GroupState,
        own_ref: &str,
    ) -> Result<MlsGroup, MlsError> {
        if self.agent
            || !valid_ref(own_ref)
            || state.engagement.is_none()
            || !state.posting_agents.is_empty()
        {
            return Err(MlsError::Policy);
        }
        let mut refs = LeafRefs::default();
        refs.0.insert(
            b64url(self.credential.signature_key.as_slice()),
            own_ref.to_owned(),
        );
        MlsGroup::new_with_group_id(
            self.provider(),
            &self.signer,
            &create_config(extensions(Some(state), &refs)?),
            GroupId::from_slice(id),
            self.credential.clone(),
        )
        .map_err(|_| MlsError::Library)
    }

    /// The signed GroupInfo (with its external public key) and the ratchet
    /// tree of the current epoch, for the sealed bundle (E9).
    pub(crate) fn join_material(&self, group: &MlsGroup) -> Result<(Vec<u8>, Vec<u8>), MlsError> {
        let info = group
            .export_group_info(self.provider().crypto(), &self.signer, false)
            .map_err(|_| MlsError::Library)?
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        let tree = group
            .export_ratchet_tree()
            .tls_serialize_detached()
            .map_err(|_| MlsError::Library)?;
        Ok((info, tree))
    }
}

/// The grant the room carries and the sponsor who signed it (A8).
pub(in crate::mls) fn sponsor_of(engagement: &EngagementState) -> Option<(Grant, [u8; 32])> {
    verify_grant(&unb64url(&engagement.grant)?).ok()
}

/// Every leaf has its server reference, except the one person who took an
/// engagement's seat: an external commit cannot carry one (K13). That leaf
/// has no reference to name, so a commit removing it stays refused.
pub(in crate::mls) fn check_refs<'a>(
    state: Option<&GroupState>,
    refs: &LeafRefs,
    members: impl Iterator<Item = &'a Leaf>,
) -> Result<(), MlsError> {
    let mut known = 0;
    let mut joiner = None;
    for leaf in members {
        if refs.0.contains_key(&b64url(&leaf.subject_key)) {
            known += 1;
        } else if joiner.is_none() && leaf.kind == Kind::Device {
            joiner = Some(leaf.identity);
        } else {
            return Err(MlsError::Policy);
        }
    }
    let sponsor = || {
        state
            .and_then(|state| state.engagement.as_ref())
            .and_then(sponsor_of)
            .map(|(_, sponsor)| sponsor)
    };
    if known != refs.0.len()
        || joiner.is_some_and(|joiner| sponsor().is_none_or(|key| key == joiner))
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}

/// The commit from `before` to `after` closes an open engagement.
pub(in crate::mls) fn closes(before: Option<&GroupState>, after: Option<&GroupState>) -> bool {
    let closed = |state: Option<&GroupState>| {
        state
            .and_then(|state| state.engagement.as_ref())
            .map(|engagement| engagement.closed)
    };
    closed(before) == Some(false) && closed(after) == Some(true)
}

/// A10 on every member: the grant, seat and lander never change, nor does
/// a room become or stop being an engagement; `closed` only moves from
/// false to true, by a sponsor's device at any time, or by any person once
/// both sides are done or the grant has ended, in one commit that removes
/// every agent leaf and adds no one; a closed room adds no one.
pub(in crate::mls) fn check_lifecycle(
    group: &MlsGroup,
    committer: &Leaf,
    staged: &StagedCommit,
    both_done: bool,
    now: u64,
) -> Result<(), MlsError> {
    let old = state_of(group.extensions()).and_then(|state| state.engagement);
    let new = state_of(staged.group_context().extensions()).and_then(|state| state.engagement);
    let (old, new) = match (old, new) {
        (None, None) => return Ok(()),
        (Some(old), Some(new)) => (old, new),
        _ => return Err(MlsError::Policy),
    };
    let adds = staged.add_proposals().next().is_some();
    if old.grant != new.grant
        || old.seat != new.seat
        || old.lander_digest != new.lander_digest
        || (old.closed && (!new.closed || adds))
    {
        return Err(MlsError::Policy);
    }
    if old.closed || !new.closed {
        return Ok(());
    }
    let (grant, sponsor) = sponsor_of(&old).ok_or(MlsError::Policy)?;
    let ended = now.saturating_add(SKEW) >= grant.closes_at;
    if committer.kind != Kind::Device
        || adds
        || !(committer.identity == sponsor || both_done || ended)
    {
        return Err(MlsError::Policy);
    }
    let removed: BTreeSet<u32> = staged
        .remove_proposals()
        .map(|remove| remove.remove_proposal().removed().u32())
        .collect();
    for member in members(group) {
        let (index, leaf) = member?;
        if leaf.kind == Kind::Agent && !removed.contains(&index.u32()) {
            return Err(MlsError::Policy);
        }
    }
    Ok(())
}
