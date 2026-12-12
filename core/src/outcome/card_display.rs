//! A typed card's display on this device and the one command that sets it
//! (docs/guidelines/app.md F3, F6; docs/guidelines/envelopes.md E2, E3;
//! DESIGN.md V7). Only a contact card's note, a settled ask's tally and, in
//! the private build, a web preview may be minimized (release.md R9). An
//! author, an agent's identity or vendor, a key change, a consent or safety
//! notice, a held send and any action still open are none of these, so no
//! state here reaches them.

use serde::{Deserialize, Serialize};

use super::Message;

/// The typed cards whose optional detail this device may minimize.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardKind {
    Contact,
    Ask,
    /// A sender-approved web preview: only the private build has one.
    Web,
}

/// This device's choice for a card that may be minimized now, at the
/// message revision it was read at. Absent where the card cannot be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CardDetail {
    pub compact: bool,
    pub revision: u64,
}

/// Setting one card's detail on this device. Nothing is sent, queued,
/// marked read or pushed; other members and devices are unaffected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "The one repainted message is returned by value."
)]
pub enum SetCardCompact {
    /// Kept on this device; the message as it now shows.
    Ok {
        message: Message,
    },
    /// The message changed since it was read; read it again.
    Stale,
    /// This card cannot be minimized or brought back now: deleted, a
    /// notice, an answer still open or unconfirmed, or a web preview that
    /// is gone, expired or not drawn on this device.
    Ineligible,
    /// This build has no such card.
    Unsupported,
    NotFound,
    Failed,
}
