//! Engagements: a sponsor's agent meets one person in a room of its own,
//! through a link (docs/guidelines/envelopes.md E7–E9;
//! docs/guidelines/agents.md A8–A10; docs/guidelines/keys.md K13).

mod admit;
mod bundle;
mod close;
mod create;
pub(crate) mod host_events;
mod join;
mod lifecycle;
mod link;
mod list;
mod outcome;
mod preview;
mod refresh;
mod sponsor;
mod wire;

pub(crate) use admit::{JoinNotice, admitted, committed, join_notices, refused};
pub use bundle::{Bundle, BundleError, MAX_SEALED, open, seal};
pub(crate) use close::{close_change, queue_close};
pub(crate) use lifecycle::{both_done, closed_in, done_received, send_done, summary};
pub(crate) use link::read_fragment;
pub use link::{EngagementToken, link};
pub use list::{EngagementEnded, Engagements, SponsorEngagement};
pub use outcome::{
    AcceptEngagement, CloseEngagement, ConfirmEngagement, DeclineEngagement, EngagementDone,
    EngagementEdits, EngagementPreview, EngagementRole, EngagementSide, EngagementStage,
    EngagementSummary, OpenEngagement, OpenerText, PendingEngagement, PendingEngagements,
    RefuseEngagement,
};
#[cfg(test)]
pub(crate) use preview::{Refused, checked};
pub(crate) use sponsor::{From, checked as request_checked, needing, receive};
pub use sponsor::{MAX_OPENER, MAX_PURPOSE, MAX_TITLE};
pub use wire::{
    Grant, Lander, LanderAi, MAX_GRANT, MAX_LANDER, MAX_LIFETIME_DAYS, WireError, lander_digest,
    seat, sign_grant, sign_lander, verify_grant, verify_lander,
};
