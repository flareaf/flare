//! Native-only wake targets and typed outcomes (docs/guidelines/push.md P3–P6).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushProvider {
    Apns,
    Fcm,
    Unifiedpush,
}

impl PushProvider {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Apns => "apns",
            Self::Fcm => "fcm",
            Self::Unifiedpush => "unifiedpush",
        }
    }

    pub(super) fn valid(self, target: &str) -> bool {
        !target.is_empty()
            && match self {
                Self::Apns => {
                    target.len() <= 200
                        && target.len().is_multiple_of(2)
                        && target.bytes().all(|b| b.is_ascii_hexdigit())
                }
                Self::Fcm => {
                    target.len() <= 4096
                        && target
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_:-".contains(&b))
                }
                // The cell owns URL, port and resolved-address checks. It
                // also knows whether its explicit local-only policy applies.
                Self::Unifiedpush => target.len() <= 2048,
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RegisterPush {
    Registered,
    RateLimited { retry_after: Option<u64> },
    Pending,
    Unreachable,
    NotSetUp,
    Invalid,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UnregisterPush {
    Unregistered,
    Unreachable,
    Failed,
}
