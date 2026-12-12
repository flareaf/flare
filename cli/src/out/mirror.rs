//! `flare mirror` as lines: its state, a gap and the status file's verdict,
//! with counts and unix times only, never a name, a text or an id
//! (docs/guidelines/mirror.md M3, M5, M6).

use serde::Serialize;

use super::Out;
use crate::mirror::{MirrorState, Status};

/// One step of `flare mirror`.
#[derive(Debug, Serialize)]
pub struct MirrorLine {
    pub step: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<&'static str>,
    /// Whole days without contact with the cell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<&'static str>,
}

impl MirrorLine {
    pub fn state(state: &'static str) -> Self {
        Self {
            step: "state",
            state: Some(state),
            days: None,
            status: None,
            verdict: None,
        }
    }

    pub fn gap(days: u64) -> Self {
        Self {
            step: "gap",
            state: None,
            days: Some(days),
            status: None,
            verdict: None,
        }
    }

    pub fn status(status: Status, verdict: &'static str) -> Self {
        Self {
            step: "status",
            state: None,
            days: None,
            status: Some(status),
            verdict: Some(verdict),
        }
    }

    fn removed(&self) -> bool {
        self.state == Some(MirrorState::Removed.name())
            || self
                .status
                .as_ref()
                .is_some_and(|status| status.state == MirrorState::Removed)
    }

    pub(super) fn plain(&self) -> String {
        if let Some(days) = self.days {
            return format!(
                "gap: no contact with the cell for {days} days; \
                 messages it held over 30 days are gone"
            );
        }
        if let (Some(status), Some(verdict)) = (&self.status, self.verdict) {
            let contact = status
                .last_contact_at
                .map_or_else(|| "never".to_owned(), |at| at.to_string());
            return format!(
                "{verdict}\t{}\t{} devices\t{} chats\tupdated_at {}\tlast_contact_at {contact}",
                status.state.name(),
                status.devices,
                status.chats,
                status.updated_at
            );
        }
        match self.state {
            Some("removed") => {
                "removed: this device was removed from the account; its files are kept".into()
            }
            Some(state) => state.to_owned(),
            None => self.step.to_owned(),
        }
    }
}

impl Out {
    /// Whether this line ends a mirror whose device was removed (M6).
    pub fn removed(&self) -> bool {
        matches!(self, Out::Mirror(line) if line.removed())
    }

    /// The process's exit code for a failed outcome: 2 usage, 3 a removed
    /// mirror, else 1.
    pub fn exit_code(&self) -> u8 {
        match self {
            Out::Error { code: "usage", .. } => 2,
            out if out.removed() => 3,
            _ => 1,
        }
    }
}
