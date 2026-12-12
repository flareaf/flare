//! Documents through the real stdio host and cell: every kind a member
//! sends read as untrusted text or facts, and long form sent on a person's
//! path (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4, A11, A12;
//! docs/guidelines/envelopes.md E10; docs/guidelines/text.md T2, T6).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "mcp_documents/fixtures.rs"]
mod fixtures;
#[path = "mcp_stdio/pair.rs"]
#[allow(dead_code)]
mod pair;
#[path = "agent_pair/fixture.rs"]
#[allow(dead_code)]
mod pairing_fixture;
#[path = "mcp_stdio/process.rs"]
#[allow(dead_code)]
mod process;
#[path = "mcp_documents/read.rs"]
mod read;
#[path = "mcp_documents/send.rs"]
mod send;
mod support;
#[path = "mcp_documents/word.rs"]
mod word;

/// A cell that stores media, as the hosted media switch would make it.
fn media_cell() -> support::Cell {
    support::Cell::start_with(&[
        ("FLARE_MEDIA", "on"),
        ("FLARE_BLOB_MIN_FREE_BYTES", "1"),
        ("FLARE_BLOB_RETENTION", "keep"),
    ])
}
