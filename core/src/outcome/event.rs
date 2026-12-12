//! Native bridge invalidations (docs/guidelines/app.md F6; envelopes.md E3).

use super::{ConnectionState, Message};

/// Native invalidations and whole changed messages (docs/guidelines/app.md F6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    ChatsChanged,
    RequestsChanged,
    MessagesChanged {
        chat_id: String,
        messages: Vec<Message>,
    },
    MessagesRemoved {
        chat_id: String,
        message_ids: Vec<String>,
    },
    MembersChanged {
        chat_id: String,
    },
    /// A chat's pin shelf changed: what is pinned, by whom or in what order.
    /// It names the chat only; no message is sent again.
    ReferencesChanged {
        chat_id: String,
    },
    CallChanged {
        call_id: String,
    },
    KeyChanged {
        contact_id: String,
    },
    DevicesChanged,
    PrivacyChanged,
    ServerInfoChanged,
    AgentsChanged,
    NeedsYouChanged,
    /// An engagement this device holds changed: made, joined, done, ended
    /// or closed. It names nothing; the list is read again.
    EngagementsChanged,
    AccountNotice {
        notice_id: String,
    },
    Connection(ConnectionState),
    /// Local transfer progress in sealed bytes.
    Progress {
        transfer_id: String,
        done: u64,
        total: u64,
    },
}
