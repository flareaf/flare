//! Account privacy preferences (wireframe 7.4, Q7, Q13;
//! docs/guidelines/app.md F3, envelopes.md E1).

use rusqlite::Connection;

use crate::engine::Core;
use crate::mls::AgentPolicy;
use crate::outcome::{Privacy, SetPrivacy, SharedSettingError};
use crate::session::Failure;
use crate::store::{StoreError, settings};

pub(crate) const READ_RECEIPTS: &str = "read_receipts";
const NEW_CHAT_TIMER: &str = "new_chat_timer";
const NEW_GROUP_AGENTS: &str = "new_group_agents";

impl Core {
    pub async fn privacy(&self) -> Privacy {
        self.with_session(|session| {
            if session.net.agent_token().is_some() {
                return Err(Failure::State);
            }
            let conn = session.store.conn();
            Ok(Privacy::Ok {
                read_receipts: receipts_on(conn)?,
                disappearing: new_chat_timer(conn)?,
                new_group_agents: new_group_agents(conn)?,
            })
        })
        .await
        .unwrap_or(Privacy::Failed)
    }

    pub async fn set_privacy(&self, key: &str, value: &str) -> SetPrivacy {
        if !valid_value(key, value) {
            return SetPrivacy::Invalid;
        }
        match self.set_shared_setting(key, value).await {
            Ok(()) => SetPrivacy::Ok,
            Err(SharedSettingError::Invalid) => SetPrivacy::Invalid,
            Err(SharedSettingError::Unavailable) => SetPrivacy::Failed,
        }
    }
}

pub(crate) fn is_privacy_key(key: &str) -> bool {
    matches!(key, READ_RECEIPTS | NEW_CHAT_TIMER | NEW_GROUP_AGENTS)
}

pub(crate) fn valid_value(key: &str, value: &str) -> bool {
    match key {
        READ_RECEIPTS => matches!(value, "on" | "off"),
        NEW_CHAT_TIMER => value == "off" || seconds(value).is_some(),
        NEW_GROUP_AGENTS => agent_policy(value).is_some(),
        _ => false,
    }
}

pub(crate) fn receipts_on(conn: &Connection) -> Result<bool, StoreError> {
    let setting = settings::get(conn, READ_RECEIPTS)?;
    Ok(setting.as_ref().is_none_or(|(value, _)| value != "off"))
}

pub(crate) fn new_chat_timer(conn: &Connection) -> Result<Option<u32>, StoreError> {
    Ok(settings::get(conn, NEW_CHAT_TIMER)?.and_then(|(value, _)| seconds(&value)))
}

pub(crate) fn new_group_agents(conn: &Connection) -> Result<AgentPolicy, StoreError> {
    let setting = settings::get(conn, NEW_GROUP_AGENTS)?;
    Ok(setting
        .as_ref()
        .and_then(|(value, _)| agent_policy(value))
        .unwrap_or(AgentPolicy::AskFirst))
}

pub(crate) fn effective_value_changed(key: &str, previous: Option<&str>, value: &str) -> bool {
    let previous = previous.unwrap_or_default();
    match key {
        READ_RECEIPTS => (previous == "off") != (value == "off"),
        NEW_CHAT_TIMER => seconds(previous) != seconds(value),
        NEW_GROUP_AGENTS => {
            agent_policy(previous).unwrap_or(AgentPolicy::AskFirst)
                != agent_policy(value).unwrap_or(AgentPolicy::AskFirst)
        }
        _ => false,
    }
}

fn seconds(value: &str) -> Option<u32> {
    match value {
        "86400" => Some(86_400),
        "604800" => Some(604_800),
        "2419200" => Some(2_419_200),
        _ => None,
    }
}

fn agent_policy(value: &str) -> Option<AgentPolicy> {
    match value {
        "allow" => Some(AgentPolicy::Allow),
        "ask_first" => Some(AgentPolicy::AskFirst),
        "forbid" => Some(AgentPolicy::Forbid),
        _ => None,
    }
}
