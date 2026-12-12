//! Device linking and consent against a real cell (ARCHITECTURE.md D5/D12;
//! docs/guidelines/keys.md K8; docs/guidelines/envelopes.md E3/E4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

#[path = "linking/approval.rs"]
mod approval;

#[path = "linking/consent.rs"]
mod consent;
#[path = "linking/journeys.rs"]
mod journeys;
#[path = "linking/recovery.rs"]
mod recovery;
