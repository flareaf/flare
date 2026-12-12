//! Exact device revocation and MLS key upkeep on a real cell
//! (ARCHITECTURE.md D5, §8; docs/guidelines/envelopes.md E4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

#[cfg(feature = "test-clock")]
#[path = "devices/maintenance.rs"]
mod maintenance;
#[cfg(feature = "test-clock")]
#[path = "devices/readmit.rs"]
mod readmit;
#[path = "devices/revocation.rs"]
mod revocation;
#[path = "devices/roster.rs"]
mod roster;
