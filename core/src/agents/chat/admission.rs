//! Validate the exact agent and authorized sibling packages before admitting
//! them to the private direct (docs/guidelines/agents.md A3–A5, envelopes.md E4).

use std::collections::HashSet;

use openmls::prelude::tls_codec::Serialize as _;
use openmls::prelude::{ExtensionType, KeyPackage, LeafNode, MlsGroup};

use super::{AgentPackage, Subjects};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
use crate::groups::build;
use crate::mls::{self, AgentPolicy, Change, Mls, group_state};
use crate::outcome::ChatKind;
use crate::session::{Failure, Session};
use crate::store::agents::{self, AdmissionMaterial, State, StoredAgent};
use crate::store::chats::{Chat, ChatState};
use crate::store::leaves;
use crate::tokens::key_package_ref;

type Admission = Result<Option<(Change, Vec<String>)>, Failure>;

pub(super) fn select_packages(
    session: &Session,
    target: &StoredAgent,
    packages: Vec<String>,
    mut devices: Subjects,
) -> Result<Vec<AgentPackage>, Failure> {
    let conn = session.store.conn();
    let prior = agents::admission_material(conn, &target.id)?;
    let keep_devices = !devices.is_empty() && leaves::snapshot_verified(conn)?;
    let host = &session.net.client.cell().host;
    let mut agent = None;
    let mut siblings = Vec::new();
    for text in packages {
        let Some(bytes) = unb64url(&text) else {
            continue;
        };
        if keep_devices
            && siblings.len() < build::MAX_REFS - 1
            && let Some((_, subject)) = person_package(session, &bytes)
            && devices.remove(&subject)
            && !leaves::admission_blocked(conn, &subject)?
        {
            siblings.push(AgentPackage {
                server_ref: key_package_ref(&bytes, host),
                bytes: text,
            });
        } else if agent.is_none()
            && agent_package(
                &session.mls,
                &session.identity,
                target,
                prior.as_ref(),
                &bytes,
            )
            .is_some()
        {
            agent = Some(AgentPackage {
                server_ref: key_package_ref(&bytes, host),
                bytes: text,
            });
        }
    }
    Ok(agent.map_or_else(Vec::new, |agent| {
        // Reserve one slot for the exact agent regardless of claim order.
        siblings.push(agent);
        siblings.rotate_right(1);
        siblings
    }))
}

pub(super) fn agent_package<'a>(
    mls: &Mls,
    sponsor: &[u8; 32],
    agent: &'a StoredAgent,
    prior: Option<&'a AdmissionMaterial>,
    bytes: &[u8],
) -> Option<(KeyPackage, &'a [u8])> {
    let current = agent.card.as_deref().zip(agent.envelope.as_deref());
    let prior = prior.map(|pair| (pair.card.as_slice(), pair.envelope.as_slice()));
    [current, prior]
        .into_iter()
        .flatten()
        .find_map(|(card, envelope)| {
            let package = mls
                .claimed_agent_package(bytes, sponsor, &agent.key, card)
                .ok()?;
            (package.leaf_node().credential().serialized_content() == envelope)
                .then_some((package, card))
        })
}

fn person_package(session: &Session, bytes: &[u8]) -> Option<(KeyPackage, [u8; 32])> {
    let package = session
        .mls
        .claimed_person_package(bytes, &session.identity)
        .ok()?;
    let node = package.leaf_node();
    if !supports_cards(node) {
        return None;
    }
    let subject = node.signature_key().as_slice().try_into().ok()?;
    Some((package, subject))
}

fn supports_cards(node: &LeafNode) -> bool {
    node.capabilities()
        .extensions()
        .contains(&ExtensionType::Unknown(mls::AGENT_CARDS_CONTEXT))
}

pub(crate) fn build_admission(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    agent_id: &str,
    packages: &[AgentPackage],
) -> Admission {
    let conn = session.store.conn();
    let agent = agents::by_id(conn, agent_id)?.ok_or(Failure::Policy)?;
    if chat.kind != ChatKind::Agent
        || chat.state != ChatState::Active
        || chat.group_id.is_none()
        || agent.state != State::Joining
        || agent.chat_id.as_deref() != Some(chat.id.as_str())
        || chat.peer_identity.as_deref() != Some(agent.key.as_slice())
        || !group_state(group).is_some_and(|state| {
            state.agents == AgentPolicy::Allow
                && state.agent_chat.as_deref() == Some(b64url(&agent.key).as_str())
        })
    {
        return Err(Failure::Policy);
    }
    let mut present = Subjects::new();
    for member in mls::members(group) {
        let (_, leaf) = member?;
        if leaf.identity != session.identity
            || (leaf.kind == Kind::Agent) != (leaf.subject_key == agent.key)
        {
            return Err(Failure::Policy);
        }
        present.insert(leaf.subject_key);
    }
    if present.contains(&agent.key) {
        return Ok(None);
    }
    if !group.is_active()
        || group
            .treesync()
            .full_leaves()
            .any(|(_, node)| !supports_cards(node))
    {
        return Err(Failure::Policy);
    }
    let (target, devices) = packages.split_first().ok_or(Failure::Policy)?;
    let bytes = package_bytes(session, target)?;
    let prior = agents::admission_material(conn, agent_id)?;
    let (exact, card) = agent_package(
        &session.mls,
        &session.identity,
        &agent,
        prior.as_ref(),
        &bytes,
    )
    .ok_or(Failure::Policy)?;
    if !build::fits(present.len(), 1) {
        return Err(Failure::Policy);
    }
    let mut adds = vec![(exact, target.server_ref.clone())];
    if leaves::snapshot_verified(conn)? {
        let count = present.len();
        for held in devices {
            if adds.len() == build::MAX_REFS || !build::fits(count, adds.len() + 1) {
                break;
            }
            let bytes = package_bytes(session, held)?;
            let (package, subject) = person_package(session, &bytes).ok_or(Failure::Policy)?;
            if !leaves::admission_blocked(conn, &subject)? && present.insert(subject) {
                adds.push((package, held.server_ref.clone()));
            }
        }
    }
    let refs = adds
        .iter()
        .map(|(_, reference)| reference.clone())
        .collect();
    Ok(Some((
        Change {
            adds,
            agent_cards: vec![card.to_vec()],
            ..Change::default()
        },
        refs,
    )))
}

fn package_bytes(session: &Session, held: &AgentPackage) -> Result<Vec<u8>, Failure> {
    let bytes = unb64url(&held.bytes).ok_or(Failure::Policy)?;
    if key_package_ref(&bytes, &session.net.client.cell().host) != held.server_ref {
        return Err(Failure::Policy);
    }
    Ok(bytes)
}

pub(crate) fn recheck_admission(
    session: &Session,
    chat: &Chat,
    group: &MlsGroup,
    agent_id: &str,
    packages: &[AgentPackage],
) -> Result<(), Failure> {
    let (expected, refs) =
        build_admission(session, chat, group, agent_id, packages)?.ok_or(Failure::Policy)?;
    let pending = group.pending_commit().ok_or(Failure::Mls)?;
    let subject = chat
        .peer_identity
        .as_deref()
        .and_then(|key| key.try_into().ok())
        .ok_or(Failure::Policy)?;
    if mls::card_bytes(pending.group_context().extensions(), subject)?
        != expected.agent_cards.first().map(Vec::as_slice)
    {
        return Err(Failure::Policy);
    }
    let mut refs: HashSet<_> = refs.into_iter().collect();
    let host = &session.net.client.cell().host;
    for proposal in pending.add_proposals() {
        let bytes = proposal
            .add_proposal()
            .key_package()
            .tls_serialize_detached()
            .map_err(|_| Failure::Mls)?;
        if !refs.remove(&key_package_ref(&bytes, host)) {
            return Err(Failure::Policy);
        }
    }
    if !refs.is_empty() {
        return Err(Failure::Policy);
    }
    Ok(())
}
