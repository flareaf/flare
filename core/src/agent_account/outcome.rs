//! Presentation for the host's enrollment (ARCHITECTURE.md §6;
//! docs/guidelines/envelopes.md E3 and text.md T3). No key, claim or token.

use std::fmt;

use serde::Serialize;

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PairOpen {
    Opened {
        code: String,
        expires_at: String,
    },
    Exists,
    InvalidLabel,
    NoCodeFree,
    /// The cell does not offer agents (`agents_not_offered`,
    /// docs/guidelines/release.md R7).
    NotOffered,
    RateLimited,
    Unreachable,
    Failed,
}

impl fmt::Debug for PairOpen {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self {
            Self::Opened { expires_at, .. } => {
                return fmt
                    .debug_struct("Opened")
                    .field("expires_at", expires_at)
                    .finish_non_exhaustive();
            }
            Self::Exists => "Exists",
            Self::InvalidLabel => "InvalidLabel",
            Self::NoCodeFree => "NoCodeFree",
            Self::NotOffered => "NotOffered",
            Self::RateLimited => "RateLimited",
            Self::Unreachable => "Unreachable",
            Self::Failed => "Failed",
        };
        fmt.write_str(state)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PairAnswered {
    Words { words: [String; 3] },
    Mismatch,
    Expired,
    Unreachable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Approval {
    pub approved_on: String,
    pub label: String,
    pub roles: Vec<String>,
    pub chats: Vec<String>,
    pub until: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PairApproved {
    Approved {
        approval: Approval,
    },
    Refused,
    Expired,
    /// Includes an approved reply whose one-time token was lost. Re-pair;
    /// the cell cannot serve the token again.
    BadReply,
    Unreachable,
    Failed,
}
