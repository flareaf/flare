//! The host's own receipts reach the consumer that made each send, on
//! `messages_wait`, Read or not: which of its sends ended and how, nothing
//! of any room, until that consumer checkpoints past them (ARCHITECTURE.md
//! §6; agents.md A1, A4; envelopes.md E2).

use rusqlite::Connection;

use super::unavailable;
use crate::agents::host::{HostError, HostMessage, HostRead, HostSender};
use crate::contacts::member_id;
use crate::engine::Core;
use crate::session::AgentSelf;
use crate::store::host_holds::{self, Outcome};

impl Core {
    /// `consumer` checkpointed past `through`: its receipts to there are
    /// dropped, never handed out again; another consumer's stay
    /// (`HostCursor::receipt`).
    pub async fn host_receipts_seen(&self, consumer: &str, through: i64) {
        let _ = self
            .with_session(|session| {
                if session.agent.is_none() {
                    return Ok(());
                }
                Ok(session
                    .store
                    .tx(|tx| host_holds::receipts_seen(tx, consumer, through))?)
            })
            .await;
    }
}

/// `consumer`'s own receipts after `since`, from the agent itself.
pub(super) fn receipts(
    conn: &Connection,
    host: &AgentSelf,
    consumer: &str,
    since: i64,
) -> HostRead<Vec<HostMessage>> {
    let rows = host_holds::receipts(conn, consumer, since).map_err(unavailable)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let (sent, reason) = match row.outcome {
                Outcome::Sent => (true, None),
                Outcome::Failed => (false, None),
                Outcome::TooLarge(max) => (false, Some(HostError::TooLarge { max })),
            };
            HostMessage {
                message_id: row.send_id.clone(),
                chat_id: row.chat_id,
                sender: HostSender {
                    member_id: member_id(&host.key),
                    name: host.card.shown_label(),
                    agent: true,
                    sponsor: None,
                },
                sent_at: row.at,
                text: None,
                reply_to: None,
                mentions_me: false,
                attachments: Vec::new(),
                answer: None,
                verdict: Some((row.send_id, sent)),
                engagement: None,
                reason,
                text_format: None,
                long_form: None,
                order: row.seq,
            }
        })
        .collect())
}
