//! A voluntary leave is an encrypted proposal another member commits.
//! The leaving state and sealed outbox entries move together (wireframe
//! 4.4; docs/guidelines/envelopes.md E2; docs/guidelines/delivery.md D15–D17).

mod deletion;

use rusqlite::{Connection, params};

use super::{change_failure, group_chat, load_group};
use crate::clock::unix_seconds;
use crate::engine::Core;
use crate::outcome::{Event, GroupChange};
use crate::session::{Failure, Session};
use crate::store::chats::{self, Chat, ChatState};
use crate::store::{StoreError, outbox};

const REPROPOSE_AFTER: u64 = 6 * 60 * 60;
// A leave waits for prior commits to settle. Proposing against a pending
// epoch would either refuse locally or send proposals that can't be merged.
const ELIGIBLE: &str = "FROM chats c WHERE c.state = 'leaving'
    AND NOT EXISTS (SELECT 1 FROM outbox o
        WHERE o.chat_id = c.id AND o.kind = 'commit' AND o.failed = 0)";

impl Core {
    pub async fn leave_group(&self, chat_id: &str) -> GroupChange {
        let result = self
            .with_session(|session| {
                let conn = session.store.conn();
                let Some(chat) = group_chat(conn, chat_id)? else {
                    return Ok((GroupChange::NotFound, false));
                };
                match chat.state {
                    ChatState::Leaving => return Ok((GroupChange::Pending, false)),
                    ChatState::Active => (),
                    _ => return Ok((GroupChange::NotFound, false)),
                }
                // A self-remove must be included by a different member.
                if chat.people + chat.agents <= 1 {
                    return Ok((GroupChange::NotAllowed, false));
                }
                if outbox::commit_waiting(conn, chat_id)? {
                    session.save(|tx| chats::set_leaving(tx, chat_id, 0))?;
                } else {
                    propose(session, &chat, unix_seconds())?;
                }
                Ok((GroupChange::Pending, true))
            })
            .await;
        match result {
            Ok((outcome, changed)) => {
                if changed {
                    self.emit(Event::ChatsChanged);
                    self.emit(Event::MembersChanged {
                        chat_id: chat_id.to_owned(),
                    });
                    self.inner.wake.notify_one();
                }
                outcome
            }
            Err(error) => change_failure(error),
        }
    }

    /// Resend an unanswered leave at the latest epoch; no plaintext is kept
    /// for an individual sealed proposal whose epoch was definitively refused.
    pub(crate) async fn repropose_leaves(&self) -> Result<(), Failure> {
        let _turn = self.inner.flush_lock.lock().await;
        let proposed = self
            .with_session(|session| {
                let now = unix_seconds();
                let due = due_leaves(session.store.conn(), now)?;
                for chat_id in &due {
                    let chat = group_chat(session.store.conn(), chat_id)?.ok_or(Failure::State)?;
                    propose(session, &chat, now)?;
                }
                Ok(!due.is_empty())
            })
            .await?;
        if proposed {
            self.inner.wake.notify_one();
        }
        Ok(())
    }
}

pub(crate) fn next_due(conn: &Connection) -> Result<Option<u64>, StoreError> {
    let last: Option<i64> = conn.query_row(
        &format!("SELECT min(coalesce(c.leave_sent_at, 0)) {ELIGIBLE}"),
        [],
        |row| row.get(0),
    )?;
    Ok(last.map(|at| {
        if at == 0 {
            0
        } else {
            (at as u64).saturating_add(REPROPOSE_AFTER)
        }
    }))
}

fn due_leaves(conn: &Connection, now: u64) -> Result<Vec<String>, StoreError> {
    let mut query = conn.prepare_cached(&format!(
        "SELECT c.id {ELIGIBLE} AND coalesce(c.leave_sent_at, 0) <= ?1 ORDER BY c.id",
    ))?;
    let rows = query.query_map(params![now.saturating_sub(REPROPOSE_AFTER) as i64], |row| {
        row.get(0)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn propose(session: &mut Session, chat: &Chat, now: u64) -> Result<(), Failure> {
    let mut group = load_group(session, chat)?;
    if !group.is_active() {
        return Err(Failure::State);
    }
    let epoch = group.epoch().as_u64();
    let token = session.mls.token(&group)?;
    let bodies = match session.mls.propose_leave(&mut group) {
        Ok(bodies) => bodies,
        Err(error) => {
            session.discard();
            return Err(error.into());
        }
    };
    session.save(|tx| {
        outbox::delete_sealed_proposals(tx, &chat.id)?;
        for body in bodies {
            outbox::queue_sealed(tx, &chat.id, &token, &body, epoch, now)?;
        }
        chats::set_leaving(tx, &chat.id, now)
    })
}
