//! flare-core: keys, MLS groups, the signed cell client and the encrypted
//! local store, shared by the app and later the CLI (ARCHITECTURE.md C1, D1,
//! D2, D3; docs/guidelines/envelopes.md E1–E5; docs/guidelines/keys.md K1,
//! K2). A host makes one `Core`, gives it a keychain and a listener, spawns
//! `Core::run`, and calls the operations its screens need.

mod account;
mod account_delete;
mod account_erase;
mod agent_account;
mod calls;
mod cards;
mod cell;
mod chats;
mod clock;
mod contacts;
mod copies;
mod device_book;
mod engine;
mod groups;
mod handles;
mod history;
mod invites;
mod keylog;
mod link;
mod lock;
mod media;
mod messages;
mod mls;
mod own;
mod profile;
mod reach_key;
mod receive;
mod report;
mod requests;
mod seal;
mod search;
mod session;
mod signup;
mod store;
mod sync;
mod verify;

#[cfg(test)]
extern crate self as flare_core;
#[cfg(test)]
mod foundation_tests;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;

pub mod agent_card;
pub mod agents;
pub mod blob;
pub mod codec;
pub mod content;
pub mod credential;
pub mod document;
pub mod engagement;
pub mod invite;
pub mod net;
pub mod notify;
pub mod outcome;
pub mod pake;
// Sender-approved link previews: the private build only (release.md R9).
#[cfg(feature = "private-link-previews")]
pub mod previews;
pub mod push;
pub mod secrets;
pub mod signing;
pub mod text;
pub mod tokens;
pub mod vault;
pub mod words;

#[cfg(any(test, feature = "test-clock"))]
pub use clock::TestClock;
pub use contacts::member_id;
pub use content::CallStep;
pub use engine::{Core, ExclusiveError, ExclusiveWriter, Listener, Settings};
pub use invites::qr;
pub use media::{MAX_SEALED, MediaMeta, MediaSource, strip};
pub use messages::Draft;
pub use mls::{Mls, MlsError};
pub use net::CellAddr;
pub use outcome::EndReason;
