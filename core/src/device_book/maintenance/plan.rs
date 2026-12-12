//! Choose exact leaves against the current tree, both before queuing and
//! before submission (ARCHITECTURE.md D5, §8; delivery.md D16–D17).

use std::collections::{HashMap, HashSet};

use openmls::prelude::{LeafNodeIndex, MlsGroup};

use super::{Actor, BATCH, QUIET};
use crate::codec::unb64url;
use crate::credential::Kind;
use crate::mls::{self, Change, GroupState, Leaf};
use crate::session::{Failure, Session};
use crate::store::{chats, leaves};

type LeafKey = [u8; 32];
pub(super) type Candidates = Vec<(LeafNodeIndex, LeafKey)>;

/// Older surviving clients cannot propagate quiet state. Rotate their
/// upgraded leaves before automatic quiet removals, but never delay a
/// verified credential revocation on account of their capabilities.
pub(super) fn preserve_holds(
    group: &MlsGroup,
    internal: bool,
    candidates: &mut Candidates,
    restricted: &HashMap<LeafKey, String>,
) {
    if internal
        && !candidates.is_empty()
        && !mls::quiet::survivors_can_hold(group, |key| {
            candidates.iter().any(|(_, leaf)| leaf == key)
        })
    {
        candidates.retain(|(_, key)| {
            restricted
                .get(key)
                .is_some_and(|reason| reason == "removed")
        });
    }
}

pub(super) fn eligible(
    actor: &Actor,
    state: Option<&GroupState>,
    internal: bool,
    leaf: &Leaf,
    at: u64,
    quiet_before: Option<u64>,
    restricted: &HashMap<LeafKey, String>,
) -> bool {
    if leaf.kind != Kind::Device {
        return false;
    }
    if leaf.identity == actor.identity {
        if restricted.contains_key(&leaf.subject_key) {
            return true;
        }
        // Order a quiet sibling removal in the own group first. Ordinary
        // chat maintenance must not race its admission sweep.
        return internal && quiet_before.is_some_and(|limit| at <= limit);
    }
    !internal
        && quiet_before.is_some_and(|limit| at <= limit)
        && state.is_none_or(|state| {
            state.may_add(&actor.identity)
                && (!state.is_admin(&leaf.identity) || state.is_admin(&actor.identity))
        })
}

pub(crate) fn build_removals(
    session: &Session,
    chat: &chats::Chat,
    group: &MlsGroup,
    targets: &[String],
) -> Result<Option<(Change, Vec<String>)>, Failure> {
    if mls::is_legacy(group)? {
        return Ok(None);
    }
    let actor = Actor::for_session(session)?;
    let now = session.maintenance.now();
    let quiet_before = now.checked_sub(QUIET + actor.jitter);
    let targets: HashSet<LeafKey> = targets
        .iter()
        .filter_map(|text| unb64url(text)?.try_into().ok())
        .collect();
    let conn = session.store.conn();
    let restricted = leaves::quiet_all(conn)?;
    let policy = mls::group_state(group);
    let mut candidates = Candidates::new();
    for member in mls::members(group) {
        let (index, leaf) = member?;
        if index == group.own_leaf_index() || !targets.contains(&leaf.subject_key) {
            continue;
        }
        let at = leaves::seen_or_now(conn, &chat.id, &leaf.subject_key, now)?;
        if eligible(
            &actor,
            policy.as_ref(),
            chat.internal,
            &leaf,
            at,
            quiet_before,
            &restricted,
        ) {
            candidates.push((index, leaf.subject_key));
            if candidates.len() == BATCH {
                break;
            }
        }
    }
    preserve_holds(group, chat.internal, &mut candidates, &restricted);
    Ok((!candidates.is_empty()).then_some((
        Change {
            removes: candidates.into_iter().map(|(index, _)| index).collect(),
            ..Change::default()
        },
        Vec::new(),
    )))
}
