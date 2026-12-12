//! Local needs-you and agent status (ARCHITECTURE.md §6; docs/guidelines/
//! envelopes.md E2–E4; app.md F6; wireframes 5.1, 5.8, 10.8).

use std::time::Duration;

use openmls::prelude::MlsGroup;
use rusqlite::Connection;

use super::{asks, held};
use crate::clock::{rfc3339, unix_millis};
use crate::codec::unb64url;
use crate::content::AppReport;
use crate::engine::Core;
use crate::outcome::{ConnectedApp, Event, NeedsYou, NeedsYouItem};
use crate::session::Failure;
use crate::store::{StoreError, agent_activity, agent_status, chats::Chat};
use crate::text::clean_name;

const MAX_NEEDS_YOU: usize = 50;
const WORKING_FOR: u64 = 60_000;
const MAX_CLOCK_AHEAD: u64 = 300_000;

pub(crate) fn affects_needs_you(conn: &Connection, chat: &str) -> Result<bool, StoreError> {
    Ok(asks::has_asks(conn, chat)? || agent_activity::has_open_for(conn, chat)?)
}

/// `after` is the arrival bound of messages, holds and engagement requests:
/// only items that arrived later.
pub(crate) fn items(
    conn: &Connection,
    me: &[u8; 32],
    (messages_after, holds_after, requests_after): (i64, i64, i64),
) -> Result<Vec<NeedsYouItem>, StoreError> {
    let mut items = crate::engagement::needing(conn, MAX_NEEDS_YOU, requests_after)?;
    let left = MAX_NEEDS_YOU - items.len();
    items.extend(held::needing(conn, me, left, holds_after)?);
    let left = MAX_NEEDS_YOU - items.len();
    if left != 0 {
        items.extend(asks::needing(
            conn,
            me,
            unix_millis(),
            left,
            messages_after,
        )?);
    }
    Ok(items)
}

impl Core {
    pub async fn needs_you(&self) -> NeedsYou {
        self.with_session(|session| {
            let all = (i64::MIN, i64::MIN, i64::MIN);
            let items = items(session.store.conn(), &session.identity, all)?;
            Ok(NeedsYou::List { items })
        })
        .await
        .unwrap_or(NeedsYou::Failed)
    }

    pub(super) async fn expire_working(&self) -> Result<Option<Duration>, Failure> {
        let now = unix_millis();
        let (mut changed, next) = self
            .with_session(|session| session.save(|tx| agent_status::expire(tx, now)))
            .await?;
        changed.sort_unstable();
        changed.dedup();
        for chat_id in changed {
            self.emit(Event::MembersChanged { chat_id });
        }
        Ok(next.map(|at| Duration::from_millis(at.saturating_sub(now).max(1))))
    }
}

pub(crate) struct Status<'a> {
    pub author: &'a [u8; 32],
    pub me: &'a [u8; 32],
    pub id: &'a str,
    pub at: u64,
    pub working: bool,
    pub app: AppReport,
}

/// Called only for an authenticated agent leaf that is still in the room.
/// A connected-app report is visible only in its exact sponsor room, even
/// if the agent includes the same report in an ordinary conversation.
pub(crate) fn receive(
    conn: &Connection,
    chat: &Chat,
    group: &MlsGroup,
    status: Status<'_>,
) -> Result<Vec<Event>, StoreError> {
    let now = unix_millis();
    if status.at == 0
        || status.at > now.saturating_add(MAX_CLOCK_AHEAD)
        || status.id.len() != 22
        || unb64url(status.id).is_none_or(|id| id.len() != 16)
    {
        return Ok(Vec::new());
    }
    let until = status.at.min(now).saturating_add(WORKING_FOR);
    let was_working = agent_status::working(conn, &chat.id, status.author, now)?;
    let is_working = status.working && now < until;
    let accepted = agent_status::set(
        conn,
        &chat.id,
        status.author,
        status.at,
        status.id,
        is_working.then_some(until),
    )?;
    let mut events = Vec::new();
    if accepted && was_working != is_working {
        events.push(Event::MembersChanged {
            chat_id: chat.id.clone(),
        });
    }
    if !matches!(&status.app, AppReport::Unchanged)
        && let Some((agent, card)) = held::own_agent(conn, chat, group, status.me)?
        && agent.key == *status.author
        && let Some(url) = card
            .ai
            .proven_url
            .as_deref()
            .and_then(|url| reqwest::Url::parse(url).ok())
    {
        let app = match status.app {
            AppReport::Connected(report) => {
                let Some(client) = clean_name(&report.client)
                    .filter(|client| url.host_str() == Some(client.as_str()))
                else {
                    return Ok(events);
                };
                let Some(last_used) =
                    rfc3339(&report.last_used).filter(|at| *at <= now / 1_000 + 300)
                else {
                    return Ok(events);
                };
                Some(ConnectedApp { client, last_used })
            }
            AppReport::SignedOut => None,
            AppReport::Unchanged => return Ok(events),
        };
        if agent_status::set_app(conn, status.author, status.at, status.id, app.as_ref())? {
            events.push(Event::AgentsChanged);
        }
    }
    Ok(events)
}
