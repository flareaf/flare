//! Resolve and recheck ordinary and explicit device Adds against the latest
//! roster, contact policy and local leaf holds (delivery.md D15–D17, D20;
//! envelopes.md E4; ARCHITECTURE.md D5, §8).

use std::collections::HashSet;

use openmls::prelude::MlsGroup;

use super::{Built, MAX_REFS, decode_key, identities};
use crate::codec::unb64url;
use crate::groups::claim::{AddedPackage, require_invitable};
use crate::mls::{self, Change, check_leaf, group_state};
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::{chats::Chat, leaves, own};
use crate::sync::commit::CommitIntent;

pub(crate) fn add(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    packages: &[AddedPackage],
    intent: &CommitIntent,
) -> Built {
    if chat.internal
        && (chat.group_id.is_none()
            || own::delivery_id(session.store.conn())?.as_deref() != chat.group_id.as_deref())
    {
        return Err(Failure::Policy);
    }
    let state = group_state(group);
    let refs_only = (chat.internal || chat.kind == ChatKind::Person)
        && state.is_none()
        && !mls::is_legacy(group)?;
    if !refs_only && (state.is_none() || chat.internal) {
        return Err(Failure::Policy);
    }
    let mut signatures: HashSet<_> = group.members().map(|member| member.signature_key).collect();
    // A completed relay expires after one signed read per old leaf, less
    // the uploader; a zero target is retained for its full lifetime (D13).
    let cap = if chat.internal {
        // The other leaves in a new device's own Welcome must all predate it.
        1
    } else {
        match signatures.len() {
            0 | 1 => MAX_REFS,
            leaves => (leaves - 1).min(MAX_REFS),
        }
    };
    let mut adds = Vec::new();
    let mut refs = Vec::new();
    let present = identities(group)?;
    let mut checked = HashSet::new();
    for held in packages {
        let identity = decode_key(&held.identity)?;
        if refs_only && identity != session.identity {
            return Err(Failure::Policy);
        }
        let bytes = unb64url(&held.bytes).ok_or(Failure::State)?;
        let package = session.mls.claimed_person_package(&bytes, &identity)?;
        let raw = package.leaf_node().signature_key().as_slice();
        let subject = raw.try_into().map_err(|_| Failure::Policy)?;
        if !allowed_device(session, chat, &identity, subject, intent)?
            || (chat.internal && !mls::quiet::supports(package.leaf_node().capabilities()))
            || !signatures.insert(raw.to_vec())
        {
            continue;
        }
        // A device of an admitted person isn't a new person. Verification
        // is about the account, not each leaf.
        if !present.contains(&identity) && checked.insert(identity) {
            let state = state.as_ref().ok_or(Failure::Policy)?;
            if !state.may_add(&session.identity) {
                return Err(Failure::Policy);
            }
            require_invitable(session.store.conn(), &identity, state.sensitive)?;
        }
        refs.push(held.server_ref.clone());
        adds.push((package, held.server_ref.clone()));
        if adds.len() == cap {
            break;
        }
    }
    Ok((!adds.is_empty()).then_some((
        Change {
            adds,
            ..Change::default()
        },
        refs,
    )))
}

/// A detached upload gave membership or admission policy time to change.
pub(crate) fn recheck_staged_add(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    intent: &CommitIntent,
) -> Result<(), Failure> {
    let pending = group.pending_commit().ok_or(Failure::Mls)?;
    let state = group_state(group);
    let mut known = identities(group)?;
    for proposal in pending.add_proposals() {
        let node = proposal.add_proposal().key_package().leaf_node();
        let leaf = check_leaf(node.credential(), node.signature_key().as_slice())?;
        if (state.is_none() && leaf.identity != session.identity)
            || !allowed_device(session, chat, &leaf.identity, &leaf.subject_key, intent)?
        {
            return Err(Failure::Policy);
        }
        if known.insert(leaf.identity) {
            let state = state.as_ref().ok_or(Failure::Policy)?;
            require_invitable(session.store.conn(), &leaf.identity, state.sensitive)?;
        }
    }
    Ok(())
}

fn allowed_device(
    session: &Session,
    chat: &Chat,
    identity: &[u8; 32],
    key: &[u8; 32],
    intent: &CommitIntent,
) -> Result<bool, Failure> {
    let conn = session.store.conn();
    if let CommitIntent::Readmit {
        subject, marker, ..
    } = intent
    {
        return Ok(chat.internal
            && identity == &session.identity
            && decode_key(subject)? == *key
            && crate::device_book::quiet_marker(conn, key)? == Some(*marker));
    }
    if identity == &session.identity && !leaves::snapshot_verified(conn)? {
        return Ok(false);
    }
    Ok(identity != &session.identity || !leaves::admission_blocked(conn, key)?)
}
