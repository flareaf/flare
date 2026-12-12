//! The host's sent result follows a durable outbox receipt, never a local
//! echo (ARCHITECTURE.md §6; docs/guidelines/agents.md A1, A4; delivery.md D17;
//! text.md T5).

mod document;
mod files_api;
mod files_limit;
mod queue;

pub use document::HostDocumentSend;
pub(super) use files_api::reply_live;
pub(super) use queue::{authorized_target, enqueue, role, target, target_is_present};

use std::time::Duration;

use rusqlite::Connection;

use super::{HostError, HostSend};
use crate::agent_card::Role;
use crate::content::Body;
use crate::engine::Core;
use crate::store::{StoreError, outbox};
use crate::text::format::TextFormat;
use crate::text::{MAX_TEXT_BYTES, clean_received_text, clean_text};

const SEND_DEADLINE: Duration = Duration::from_secs(30);

impl Core {
    pub async fn host_send(&self, chat: &str, text: &str, reply_to: Option<&str>) -> HostSend {
        self.host_send_formatted(chat, text, reply_to, None).await
    }

    /// [`Core::host_send`] with an explicit grammar (text.md T5). The marker
    /// rides in the exact packet a sponsor approves; the role, the room and
    /// any hold are the same as without it, and a held send shows the
    /// sponsor its literal source. A formatted text is never cut, since a
    /// cut could leave a fence or a link open: over the limit once cleaned,
    /// it is refused before anything is held or queued.
    pub async fn host_send_formatted(
        &self,
        chat: &str,
        text: &str,
        reply_to: Option<&str>,
        format: Option<TextFormat>,
    ) -> HostSend {
        self.host_text(chat, text, reply_to, format, &queue::Route::default())
            .await
    }

    /// A text send whose live room must also grant `route.also`, and whose
    /// held receipt belongs to `route.consumer`.
    async fn host_text(
        &self,
        chat: &str,
        text: &str,
        reply_to: Option<&str>,
        format: Option<TextFormat>,
        route: &queue::Route<'_>,
    ) -> HostSend {
        let body = match format {
            Some(_) => {
                let cleaned = clean_text(text);
                if cleaned.len() > MAX_TEXT_BYTES {
                    return HostSend::Failed(HostError::TooLarge { max: None });
                }
                cleaned
            }
            None => clean_received_text(text),
        };
        let body = Body::Text {
            body,
            reply_to: reply_to.map(str::to_owned),
            mentions: Vec::new(),
            forwarded: false,
        };
        self.host_post(chat, Role::Send, (body, format), route)
            .await
    }

    pub async fn host_react(&self, chat: &str, message: &str, emoji: &str) -> HostSend {
        let body = Body::Reaction {
            target: message.to_owned(),
            emoji: emoji.to_owned(),
            remove: false,
        };
        self.host_post(chat, Role::React, (body, None), &queue::Route::default())
            .await
    }

    pub async fn host_ask(&self, chat: &str, question: &str, options: Vec<String>) -> HostSend {
        let body = Body::Ask {
            question: question.to_owned(),
            options,
        };
        self.host_post(chat, Role::Ask, (body, None), &queue::Route::default())
            .await
    }

    async fn host_post(
        &self,
        id: &str,
        role: Role,
        body: (Body, Option<TextFormat>),
        route: &queue::Route<'_>,
    ) -> HostSend {
        let result = self
            .with_session(|session| queue::plan(session, id, role, body, route))
            .await;
        match result {
            Ok(Ok(queue::Work::Await(seq, message_id))) => {
                self.await_entry(seq, HostSend::Sent { message_id }).await
            }
            Ok(Ok(queue::Work::Answer(answer))) => {
                self.inner.wake.notify_one();
                answer
            }
            Ok(Err(error)) => HostSend::Failed(error),
            Err(_) => HostSend::Failed(HostError::Unavailable),
        }
    }

    pub async fn host_status(&self, id: &str, working: bool) -> HostSend {
        match self
            .with_session(|session| queue::status(session, id, working))
            .await
        {
            Ok(Ok(Some(seq))) => self.await_entry(seq, HostSend::Status).await,
            Ok(Ok(None)) => HostSend::Status,
            Ok(Err(error)) => HostSend::Failed(error),
            Err(_) => HostSend::Failed(HostError::Unavailable),
        }
    }

    pub(super) async fn await_entry(&self, seq: i64, sent: HostSend) -> HostSend {
        self.inner.wake.notify_one();
        let late = HostSend::Failed(HostError::Unavailable);
        self.await_send(sent, late, |conn| {
            Ok(match outbox::host_send_failed(conn, seq)? {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) => None,
            })
        })
        .await
    }

    /// `late` answers a send still unsettled at the deadline, or when the
    /// host goes offline before its receipt.
    async fn await_send(
        &self,
        sent: HostSend,
        late: HostSend,
        mut receipt: impl FnMut(&Connection) -> Result<Option<bool>, StoreError>,
    ) -> HostSend {
        let settled = tokio::time::timeout(SEND_DEADLINE, async {
            loop {
                let signal = self.inner.host_settled.notified();
                tokio::pin!(signal);
                signal.as_mut().enable();
                match self
                    .with_session(|session| {
                        Ok(match super::authenticated(session) {
                            Ok(_) => Ok(receipt(session.store.conn())?),
                            Err(error) => Err(error),
                        })
                    })
                    .await
                {
                    Ok(Ok(Some(true))) => return Some(sent),
                    Ok(Ok(Some(false))) => return Some(HostSend::Refused),
                    Ok(Ok(None)) => signal.await,
                    // Offline before its receipt: the send goes on as `late` says.
                    Ok(Err(HostError::Unavailable)) => return None,
                    Ok(Err(error)) => return Some(HostSend::Failed(error)),
                    Err(_) => return Some(HostSend::Failed(HostError::Unavailable)),
                }
            }
        })
        .await;
        settled.ok().flatten().unwrap_or(late)
    }
}
