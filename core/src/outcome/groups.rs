//! Group outcomes and settings, with opaque ids only (docs/guidelines/app.md F3,
//! docs/guidelines/envelopes.md E3; wireframes 4.1–4.4, 11.2).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::Verification;
pub use crate::mls::{AgentPolicy, Who};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Person,
    Group,
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Add,
    Remove,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CreateGroup {
    Started { chat_id: String },
    InvalidName,
    NoMembers,
    NotReachable { names: Vec<String> },
    Spent { names: Vec<String> },
    Outdated { names: Vec<String> },
    Unverified { names: Vec<String> },
    Unreachable,
    RateLimited,
    Full,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GroupChange {
    Done,
    Pending,
    NotAllowed,
    NotFound,
    InvalidName,
    NotReachable { names: Vec<String> },
    Unverified { names: Vec<String> },
    Unreachable,
    RateLimited,
    Full,
    Failed,
}

/// A patch; omitted fields keep their values at the epoch this commit builds from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupSettings {
    pub name: Option<String>,
    pub sensitive: Option<bool>,
    pub agent_policy: Option<AgentPolicy>,
    pub add_members: Option<Who>,
    pub change_settings: Option<Who>,
    pub send_messages: Option<Who>,
    pub admin_changes: Option<BTreeMap<String, bool>>,
    pub agents_answer_people_only: Option<bool>,
    /// Absent keeps the photo; an explicit null removes it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "photo_patch"
    )]
    pub photo: Option<Option<String>>,
}

fn photo_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupInfo {
    pub chat_id: String,
    pub name: String,
    pub group_photo: Option<String>,
    pub people: u32,
    pub agents: u32,
    pub sensitive: bool,
    pub agent_policy: AgentPolicy,
    pub add_members: Who,
    pub change_settings: Who,
    pub send_messages: Who,
    pub agents_answer_people_only: bool,
    pub members: Vec<GroupMember>,
    pub me: MyPermissions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupMember {
    pub id: String,
    pub name: Option<String>,
    pub kind: MemberKindOut,
    pub admin: bool,
    pub me: bool,
    pub verification: Option<Verification>,
    /// The engagement room's sponsor, named by the link and checked against
    /// the key log rather than as a contact (agents.md A8): `verification`
    /// is `automatic` once that check passed, and there is nothing to compare.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sponsor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberKindOut {
    Person,
    Agent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MyPermissions {
    pub admin: bool,
    pub can_add: bool,
    pub can_change_settings: bool,
    pub can_send: bool,
    pub can_manage_permissions: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GroupInfoResult {
    Ok { info: GroupInfo },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Candidates {
    Ok { candidates: Vec<Candidate> },
    NotFound,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub contact_id: String,
    pub name: Option<String>,
    pub verification: Verification,
    pub reachable: bool,
    pub talked_since: Option<u64>,
    pub groups_in_common: Vec<String>,
    pub member: bool,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn group_outcomes_use_bridge_names() {
        assert_eq!(to_value(ChatKind::Group).unwrap(), "group");
        assert_eq!(
            to_value(GroupChange::Pending).unwrap(),
            json!({"status": "pending"})
        );
        assert_eq!(
            to_value(CreateGroup::Started {
                chat_id: "chat-id".to_owned()
            })
            .unwrap(),
            json!({"status": "started", "chatId": "chat-id"}),
        );
    }

    #[test]
    fn persisted_settings_intent_distinguishes_removal_from_omission() {
        use crate::sync::commit::CommitIntent;

        for photo in [None, Some(None), Some(Some("_9j_".to_owned()))] {
            let state = GroupSettings {
                photo: photo.clone(),
                ..GroupSettings::default()
            };
            let encoded = to_value(CommitIntent::Settings { state }).unwrap();
            assert_eq!(
                encoded["state"].get("photo").cloned(),
                photo.as_ref().map(|value| json!(value))
            );
            assert!(matches!(
                serde_json::from_value(encoded).unwrap(),
                CommitIntent::Settings { state } if state.photo == photo
            ));
        }
    }
}
