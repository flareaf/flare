//! Group state (0xF1A0) and leaf server references (0xF1A1) are carried in
//! the encrypted MLS GroupContext (ARCHITECTURE.md §1, §4, §7;
//! docs/guidelines/envelopes.md E1, E4; backend decision 21; wireframes 4.4, 11.2).

use std::collections::{BTreeMap, BTreeSet};

use openmls::prelude::*;
use serde::{Deserialize, Serialize};

use super::{MlsError, agent_admission, agent_cards, member_key, scoped_agents};
use crate::codec::{b64url, unb64url};
use crate::credential::Kind;
#[path = "engagement_state.rs"]
mod engagement_state;
pub use engagement_state::EngagementState;
pub(super) use engagement_state::{check_lifecycle, check_refs, closes, sponsor_of};

pub const GROUP_STATE: u16 = 0xF1A0;
pub const LEAF_REFS: u16 = 0xF1A1;
pub const TREE_BLOB: u16 = 0xF1A3;
/// Q8: groups up to this size start with open permissions.
pub const OPEN_GROUP_MAX: usize = 12;
const PHOTO_MAX: usize = 8192;
pub(super) const REQUIRED: [ExtensionType; 2] = [
    ExtensionType::Unknown(GROUP_STATE),
    ExtensionType::Unknown(LEAF_REFS),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPolicy {
    Allow,
    AskFirst,
    Forbid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    Everyone,
    Admins,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupState {
    pub name: String,
    #[serde(default)]
    pub photo: Option<String>,
    pub agents: AgentPolicy,
    pub sensitive: bool,
    pub admins: Vec<String>,
    pub add_members: Who,
    pub link_asks_admins: bool,
    pub change_settings: Who,
    pub send_messages: Who,
    pub posting_agents: Vec<String>,
    pub agents_answer_people_only: bool,
    /// Exact intended peer of a sponsor–agent 1:1, never a user-editable setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_chat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engagement: Option<EngagementState>,
}

impl GroupState {
    pub fn new(name: &str, creator: &[u8; 32], people: usize) -> Self {
        let who = if people <= OPEN_GROUP_MAX {
            Who::Everyone
        } else {
            Who::Admins
        };
        Self {
            name: name.to_owned(),
            photo: None,
            agents: AgentPolicy::AskFirst,
            sensitive: false,
            admins: vec![b64url(creator)],
            add_members: who,
            link_asks_admins: true,
            change_settings: who,
            send_messages: who,
            posting_agents: Vec::new(),
            agents_answer_people_only: true,
            agent_chat: None,
            engagement: None,
        }
    }

    pub fn may_add(&self, member: &[u8; 32]) -> bool {
        self.add_members == Who::Everyone || self.is_admin(member)
    }

    pub fn may_change_settings(&self, member: &[u8; 32]) -> bool {
        self.change_settings == Who::Everyone || self.may_manage_permissions(member)
    }

    pub fn may_manage_permissions(&self, member: &[u8; 32]) -> bool {
        self.admins.is_empty() || self.is_admin(member)
    }

    pub fn is_admin(&self, identity: &[u8; 32]) -> bool {
        self.admins.contains(&b64url(identity))
    }

    pub fn may_post(&self, sender: &[u8; 32]) -> bool {
        self.may_post_as(sender, Kind::Device)
    }

    pub fn may_post_as(&self, sender: &[u8; 32], kind: Kind) -> bool {
        may_post_with(
            self.send_messages,
            &self.admins,
            &self.posting_agents,
            sender,
            kind,
        )
    }
}

pub(crate) fn may_post_with(
    who: Who,
    admins: &[String],
    posting_agents: &[String],
    member: &[u8; 32],
    kind: Kind,
) -> bool {
    if who == Who::Everyone {
        return true;
    }
    let allowed = match kind {
        Kind::Device => admins,
        Kind::Agent => posting_agents,
    };
    !allowed.is_empty() && allowed.contains(&b64url(member))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeafRefs(pub BTreeMap<String, String>);

/// `None` from `read` means genuinely legacy, not invalid or direct.
pub(super) struct Context {
    pub state: Option<GroupState>,
    pub refs: LeafRefs,
    pub has_agent_cards: bool,
}

pub(super) fn read(extensions: &Extensions<GroupContext>) -> Result<Option<Context>, MlsError> {
    let state = extensions.unknown(GROUP_STATE);
    let refs = extensions.unknown(LEAF_REFS);
    let required = extensions.required_capabilities();
    let types = required.map_or(&[][..], RequiredCapabilitiesExtension::extension_types);
    let cards = extensions.unknown(agent_cards::CONTEXT).is_some();
    // A context may require only what Flare builds into one. A delayed
    // Welcome to a 1.0.x package that advertised the retired rejoin room
    // capability (0xF1A6) cannot open such a room as a visible group.
    if cards != types.contains(&ExtensionType::Unknown(agent_cards::CONTEXT))
        || (cards && refs.is_none())
        || types
            .iter()
            .any(|ty| !REQUIRED.contains(ty) && *ty != ExtensionType::Unknown(agent_cards::CONTEXT))
    {
        return Err(MlsError::Policy);
    }
    if state.is_none() && refs.is_none() && !REQUIRED.iter().any(|ty| types.contains(ty)) {
        return Ok(None);
    }
    let refs = refs.ok_or(MlsError::Policy)?;
    if !REQUIRED.iter().all(|ty| types.contains(ty))
        || !required.is_some_and(|rc| rc.credential_types().contains(&CredentialType::Basic))
    {
        return Err(MlsError::Policy);
    }
    let state: Option<GroupState> = state.map(decode).transpose()?;
    if let Some(state) = &state {
        validate_photo(state)?;
    }
    let refs: LeafRefs = decode(refs)?;
    let mut values = BTreeSet::new();
    if refs
        .0
        .values()
        .any(|value| !valid_ref(value) || !values.insert(value))
    {
        return Err(MlsError::Policy);
    }
    Ok(Some(Context {
        state,
        refs,
        has_agent_cards: cards,
    }))
}

fn decode<T: serde::de::DeserializeOwned>(extension: &UnknownExtension) -> Result<T, MlsError> {
    serde_json::from_slice(&extension.0).map_err(|_| MlsError::Policy)
}

pub(super) fn valid_ref(value: &str) -> bool {
    value.split_once('@').is_some_and(|(id, host)| {
        !id.is_empty()
            && !id.contains(|ch: char| ch == '/' || ch.is_whitespace())
            && !host.is_empty()
            && host.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'-' | b':')
            })
    })
}

pub(super) fn validate_photo(state: &GroupState) -> Result<(), MlsError> {
    if state.photo.as_ref().is_some_and(|photo| {
        photo.len() > (PHOTO_MAX * 4).div_ceil(3)
            || unb64url(photo).is_none_or(|bytes| bytes.len() > PHOTO_MAX)
    }) {
        return Err(MlsError::Policy);
    }
    Ok(())
}

pub fn group_state(group: &MlsGroup) -> Option<GroupState> {
    state_of(group.extensions())
}

pub(super) fn state_of(extensions: &Extensions<GroupContext>) -> Option<GroupState> {
    let mut state = decode::<GroupState>(extensions.unknown(GROUP_STATE)?).ok()?;
    if validate_photo(&state).is_err() {
        state.photo = None;
    }
    Some(state)
}

pub(crate) fn admitted_refs(group: &MlsGroup) -> Result<LeafRefs, MlsError> {
    Ok(read(group.extensions())?.map_or_else(LeafRefs::default, |context| context.refs))
}

#[cfg(test)]
pub fn leaf_refs(group: &MlsGroup) -> LeafRefs {
    group
        .extensions()
        .unknown(LEAF_REFS)
        .and_then(|refs| decode(refs).ok())
        .unwrap_or_default()
}

/// Authenticate the staged tree and validate its application context.
pub(super) fn validate_welcome(
    welcome: &StagedWelcome,
    own: &[u8; 32],
    own_kind: Kind,
) -> Result<(Vec<[u8; 32]>, Option<GroupState>), MlsError> {
    let group = welcome.group_context();
    let extensions = group.extensions();
    let context = read(extensions)?;
    let named = context
        .as_ref()
        .is_some_and(|context| context.state.is_some());
    let cards = agent_cards::Cards::read(extensions)?;
    let now = crate::clock::unix_seconds();
    let mut others = Vec::new();
    let mut signatures = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut agents = BTreeSet::new();
    for member in welcome.members() {
        let leaf = super::check_leaf_at(&member.credential, &member.signature_key, now)?;
        agent_admission::member(&cards, &leaf, Some(now))?;
        let identity = member_key(&leaf);
        if (named || leaf.kind == Kind::Device) && &identity != own && !others.contains(&identity) {
            others.push(identity);
        }
        if leaf.kind == Kind::Device {
            identities.insert(b64url(&identity));
        } else {
            agents.insert(b64url(&leaf.subject_key));
        }
        if context.is_none() {
            continue;
        }
        let subject = b64url(&leaf.subject_key);
        if !signatures.insert(subject) {
            return Err(MlsError::Policy);
        }
    }
    if cards.records().count() != agents.len() {
        return Err(MlsError::Leaf);
    }
    let state = match context {
        None => None,
        Some(context) => {
            if !context.refs.0.keys().eq(signatures.iter())
                || context.state.as_ref().is_some_and(|state| {
                    state.admins.iter().any(|admin| !identities.contains(admin))
                        || state
                            .posting_agents
                            .iter()
                            .any(|agent| !agents.contains(agent))
                })
            {
                return Err(MlsError::Policy);
            }
            check_agent_room(context.state.as_ref(), &identities, &agents, extensions)?;
            context.state
        }
    };
    let direct_others = if own_kind == Kind::Device { 1 } else { 2 };
    if state.is_none() && (identities.len() != 2 || others.len() != direct_others) {
        return Err(MlsError::Policy);
    }
    scoped_agents::check_agent_count(state.as_ref(), agents.len())?;
    for (_, entry) in cards.records() {
        scoped_agents::check_scope(group.group_id().as_slice(), state.as_ref(), &entry.card)?;
    }
    Ok((others, state))
}

pub fn required() -> RequiredCapabilitiesExtension {
    RequiredCapabilitiesExtension::new(&REQUIRED, &[], &[CredentialType::Basic])
}

pub(super) fn check_agent_room(
    state: Option<&GroupState>,
    people: &BTreeSet<String>,
    agents: &BTreeSet<String>,
    extensions: &Extensions<GroupContext>,
) -> Result<(), MlsError> {
    let Some(expected) = state.and_then(|state| state.agent_chat.as_ref()) else {
        return Ok(());
    };
    let key = unb64url(expected)
        .and_then(|key| <[u8; 32]>::try_from(key).ok())
        .filter(|key| b64url(key) == *expected)
        .ok_or(MlsError::Policy)?;
    let sponsor = people.first().ok_or(MlsError::Policy)?;
    if people.len() != 1 || agents.iter().any(|agent| agent != expected) {
        return Err(MlsError::Policy);
    }
    if !agents.is_empty()
        && agent_cards::card_for(extensions, &key)?.is_none_or(|card| card.sponsor != *sponsor)
    {
        return Err(MlsError::Policy);
    }
    Ok(())
}

pub fn extensions(
    state: Option<&GroupState>,
    refs: &LeafRefs,
) -> Result<Extensions<GroupContext>, MlsError> {
    extensions_with_cards(state, refs, None)
}

pub(super) fn extensions_with_cards(
    state: Option<&GroupState>,
    refs: &LeafRefs,
    cards: Option<Extension>,
) -> Result<Extensions<GroupContext>, MlsError> {
    let extra = if cards.is_some() {
        Some(ExtensionType::Unknown(agent_cards::CONTEXT))
    } else {
        None
    };
    let capabilities = extra.map_or_else(required, |extra| {
        RequiredCapabilitiesExtension::new(
            &[REQUIRED[0], REQUIRED[1], extra],
            &[],
            &[CredentialType::Basic],
        )
    });
    let mut extensions = vec![
        Extension::RequiredCapabilities(capabilities),
        encode(LEAF_REFS, refs)?,
    ];
    if let Some(state) = state {
        validate_photo(state)?;
        extensions.push(encode(GROUP_STATE, state)?);
    }
    extensions.extend(cards);
    Extensions::from_vec(extensions).map_err(|_| MlsError::Policy)
}

fn encode(type_id: u16, value: &impl Serialize) -> Result<Extension, MlsError> {
    let bytes = serde_json::to_vec(value).map_err(|_| MlsError::Policy)?;
    Ok(Extension::Unknown(type_id, UnknownExtension(bytes)))
}

#[cfg(test)]
#[path = "ext_tests.rs"]
mod tests;
