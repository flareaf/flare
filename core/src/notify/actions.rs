//! Native actions recheck the exact displayed item and current settings
//! inside the same transaction that makes a choice (app.md F2–F4, E3).

use rusqlite::Connection;

use super::{Preview, rows};
use crate::Core;
use crate::agents::asks::AnswerSource;
use crate::outcome::{AnswerAsk, Verdict, WithoutAsking};
use crate::store::StoreError;

// The platform has already authenticated the action and supplied only its
// metadata. Recheck foreground after reading persisted settings to reject a
// tap overtaken by a suspend or a change to more private previews.
pub(crate) fn actions_allowed(
    conn: &Connection,
    from_agent: bool,
    foreground: fn() -> bool,
) -> Result<bool, StoreError> {
    let settings = rows::get(conn)?;
    Ok(settings.preview != Preview::NewMessage && (!from_agent || settings.agents) && foreground())
}

#[derive(Clone, Copy)]
pub(crate) struct HeldButton<'a> {
    pub chat_id: &'a str,
    pub foreground: fn() -> bool,
}

impl Core {
    /// Answer only a still-pending ask with these exact displayed choices.
    pub async fn answer_notification_ask(
        &self,
        chat_id: &str,
        ask_id: &str,
        option: u32,
        options: &[String],
        foreground: fn() -> bool,
    ) -> AnswerAsk {
        self.answer_local(
            chat_id,
            ask_id,
            option,
            AnswerSource::Notification {
                options,
                foreground,
            },
        )
        .await
    }

    /// A notification decision never grants permission for future sends.
    pub async fn decide_notification_send(
        &self,
        chat_id: &str,
        send_id: &str,
        approve: bool,
        foreground: fn() -> bool,
    ) -> Verdict {
        self.send_verdict(
            send_id,
            approve.then_some(WithoutAsking::NotYet),
            Some(HeldButton {
                chat_id,
                foreground,
            }),
        )
        .await
    }
}
