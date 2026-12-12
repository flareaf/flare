//! What the server does between a handler and the store
//! (docs/threesix-lineage.md "Kept as is"; ARCHITECTURE.md §5): a handler
//! reads a request and writes a response, the store runs SQL, and the rules
//! live here. Nothing in this module names an HTTP status.

pub mod accounts;
pub mod admin;
pub mod agents;
pub mod blob_body;
pub mod blob_complete;
pub mod blob_read;
pub mod blob_sweep;
pub mod blobs;
pub mod engagements;
pub mod fanout;
pub mod groups;
pub mod handles;
pub mod keys;
pub mod mailbox;
pub mod pairing;
pub mod stream;
pub mod windows;
