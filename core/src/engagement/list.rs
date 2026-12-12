//! The engagements this account sponsors, for the app's list: each room's
//! title and agent, its stage, and its link while the seat is still open
//! (docs/guidelines/agents.md A8–A10; docs/guidelines/envelopes.md E7, E8;
//! docs/guidelines/keys.md K13; docs/guidelines/app.md F2). Once the seat
//! is taken, declined, expired or the room closed, no link comes back.

use serde::Serialize;

use super::outcome::{EngagementSide, EngagementStage};
use super::{EngagementToken, link, summary, verify_lander};
use crate::engine::Core;
use crate::outcome::Composer;
use crate::store::agent_activity::visible_chat_id;
use crate::store::chats;
use crate::store::engagements::{self, Ended};

/// How the cell ended an invite no one took.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EngagementEnded {
    Declined,
    Expired,
}

/// One engagement this account sponsors. Its title and agent are the
/// lander's, drawn as text (T1, T2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SponsorEngagement {
    pub chat_id: String,
    pub title: String,
    pub agent_label: String,
    pub state: EngagementStage,
    pub ended: Option<EngagementEnded>,
    pub done_by: Vec<EngagementSide>,
    /// Unix seconds; zero until known.
    pub closes_at: u64,
    pub opened_at: u64,
    /// The link to share again, only while no one has taken the seat.
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Engagements {
    List { items: Vec<SponsorEngagement> },
    Failed,
}

impl Core {
    /// The engagements this account sponsors, newest first. A room whose
    /// lander this device has not learned yet is left out until it has.
    pub async fn engagements(&self) -> Engagements {
        self.with_session(|session| {
            if session.agent.is_some() {
                return Ok(Engagements::List { items: Vec::new() });
            }
            let conn = session.store.conn();
            let account = session.account()?;
            let server = account.server.unwrap_or(account.cell_host);
            let mut items = Vec::new();
            for row in engagements::sponsored(conn)? {
                let chat_id = match row.room_chat_id.clone() {
                    Some(chat_id) => Some(chat_id),
                    None => visible_chat_id(conn, &row.mls_id)?,
                };
                let Some(chat) = chat_id
                    .map(|id| chats::by_id(conn, &id))
                    .transpose()?
                    .flatten()
                else {
                    continue;
                };
                let mut composer = Composer::Open;
                let (Some(room), Some((lander, _))) = (
                    summary(conn, &chat, &mut composer)?,
                    row.lander
                        .as_deref()
                        .and_then(|wire| verify_lander(wire).ok()),
                ) else {
                    continue;
                };
                let open = room.state == EngagementStage::Open && row.seat_open;
                let link = (open && row.ended.is_none()).then(|| {
                    let token = EngagementToken {
                        selector: row.selector.clone(),
                        host: row.host.clone(),
                        secret: row.secret,
                    };
                    link(&server, &token, &row.key)
                });
                items.push(SponsorEngagement {
                    chat_id: chat.id,
                    title: lander.title,
                    agent_label: lander.agent_label,
                    state: room.state,
                    ended: row.ended.map(|ended| match ended {
                        Ended::Declined => EngagementEnded::Declined,
                        Ended::Expired => EngagementEnded::Expired,
                    }),
                    done_by: room.done_by,
                    closes_at: room.closes_at,
                    opened_at: row.opened_at,
                    link,
                });
            }
            Ok(Engagements::List { items })
        })
        .await
        .unwrap_or(Engagements::Failed)
    }
}
