//! Presentation for account notices and local shared settings (F3, F6;
//! ARCHITECTURE.md D12). No own conversation id crosses this boundary.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    DeviceLinked,
    AgentPaired,
    AgentRevoked,
    KeyLogForeignBinding,
    KeyLogServerFreed,
    KeyLogVrfKey,
}

impl NoticeKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DeviceLinked => "device_linked",
            Self::AgentPaired => "agent_paired",
            Self::AgentRevoked => "agent_revoked",
            Self::KeyLogForeignBinding => "key_log_foreign_binding",
            Self::KeyLogServerFreed => "key_log_server_freed",
            Self::KeyLogVrfKey => "key_log_vrf_key",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "device_linked" => Self::DeviceLinked,
            "agent_paired" => Self::AgentPaired,
            "agent_revoked" => Self::AgentRevoked,
            "key_log_foreign_binding" => Self::KeyLogForeignBinding,
            "key_log_server_freed" => Self::KeyLogServerFreed,
            "key_log_vrf_key" => Self::KeyLogVrfKey,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub id: String,
    pub event: NoticeKind,
    pub name: String,
    pub approved_on: String,
    pub device_id: Option<String>,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Notices {
    Ok { notices: Vec<Notice> },
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DismissNotice {
    Done,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedSettingError {
    Invalid,
    Unavailable,
}
