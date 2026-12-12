//! Fan-out of one ciphertext to a group's mailboxes
//! (docs/guidelines/delivery.md D1, D4, D5, D8, D9, D17): the bytes are
//! queued once in every member mailbox, in one transaction with the answer
//! kept for a retry, and the mailboxes are told afterwards. Nothing here
//! knows or asks who sent them.

use axum::body::Bytes;

use crate::address::GroupId;
use crate::api::delivery::mailbox::ItemKind;
use crate::cells::handoff;
use crate::error::ApiResult;
use crate::service::mailbox::{arrived, uninterrupted};
use crate::state::AppState;

/// Where a send's answer is kept: this, then the group's id.
pub const SEND_SCOPE: &str = "send:";
/// How long a send's answer is kept. A client retries within seconds, or
/// when it is back online; a message sent again after this is delivered
/// again, and the client's MLS state drops the copy (D17).
pub const SEND_ANSWER_KEPT: time::Duration = time::Duration::days(1);

/// Delivers `bytes` to the group once per `key`. The write and its wakes
/// are one piece of work: a sender that hangs up must not leave a message
/// queued and nobody told (D5).
pub async fn send(app: &AppState, group: GroupId, key: String, bytes: Bytes) -> ApiResult<()> {
    let app = app.clone();
    uninterrupted(async move {
        let now = app.clock.unix();
        let (group, scope) = (group.to_string(), format!("{SEND_SCOPE}{group}"));
        let kind = ItemKind::Message;
        let sent = app
            .store
            .fan_out(group, kind, Vec::from(bytes), scope, key, now);
        // A retry reached nothing, so it wakes nobody.
        for mailbox_id in sent.await? {
            arrived(&app, mailbox_id);
        }
        handoff::kick(&app);
        Ok(())
    })
    .await
}
