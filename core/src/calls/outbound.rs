//! Outbox authorization for ephemeral MLS negotiation (envelopes.md E1/E4; delivery.md D2).

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::authority::Direct;
use super::state::Calls;
use super::wire::{Wire, fresh, target};
use crate::clock::unix_seconds;
use crate::codec::{b64url, random};
use crate::content::{Body, CallFrame, Envelope};
use crate::session::Session;
use crate::store::{StoreError, chats::Chat, outbox};
impl Calls {
    /// Queued plaintext stays in SQLCipher. It cannot be sealed or replayed
    /// after restart, membership loss, a superseding offer or the send window.
    pub(crate) fn keep_queued(
        &self,
        session: &Session,
        chat: &Chat,
        group: &MlsGroup,
        bytes: &[u8],
        enabled: bool,
    ) -> bool {
        let Ok(envelope) = Envelope::from_bytes(bytes) else {
            return true;
        };
        if !matches!(&envelope.body, Body::CallSignal(_)) {
            return true;
        }
        let Some(wire) = from_body(envelope.body) else {
            return false;
        };
        if !enabled || !fresh(self.1.now(), envelope.sent_at) {
            return false;
        }
        let Ok(direct) = Direct::inspect(session, chat, group) else {
            return false;
        };
        if wire
            .target
            .is_some_and(|subject| !direct.admits_peer(subject))
        {
            return false;
        }
        self.0.lock().is_ok_and(|book| {
            book.calls.get(&wire.id).is_some_and(|call| {
                call.chat == chat.id
                    && call.own_net(&session.net)
                    && call.peer.is_none_or(|peer| direct.admits_peer(peer))
                    && call.permits(&wire)
            }) || book.busy.iter().any(|entry| {
                entry.chat == chat.id
                    && entry.wire == wire
                    && std::ptr::eq(entry.net.as_ptr(), session.net.as_ref())
            })
        })
    }
}

pub(super) fn from_body(body: Body) -> Option<Wire> {
    let Body::CallSignal(CallFrame {
        call_id,
        offer_id,
        target: raw,
        step,
        payload,
    }) = body
    else {
        return None;
    };
    Some(Wire {
        id: call_id,
        round: offer_id,
        target: target(raw.as_deref())?,
        step,
        payload,
    })
}

pub(super) fn queue(
    conn: &Connection,
    chat: &str,
    wire: &Wire,
    now: u64,
) -> Result<(), StoreError> {
    let envelope = Envelope::new(
        b64url(&random::<16>()),
        now,
        Body::CallSignal(CallFrame {
            call_id: wire.id.clone(),
            offer_id: wire.round.clone(),
            target: wire.target.as_ref().map(|key| b64url(key)),
            step: wire.step,
            payload: wire.payload.clone(),
        }),
    );
    let plaintext = envelope.to_bytes().map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, chat, None, &plaintext, unix_seconds())
}
