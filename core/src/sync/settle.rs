//! The cell's answer to one send. A refusal can name a delay or prove the
//! bytes lost an epoch race; no answer proves neither (docs/guidelines/
//! delivery.md D9, D15–D17; roadmap task 03).

mod activity;
pub(super) mod dispatch;

use super::commit_apply;
use crate::clock::{unix_millis, unix_seconds};
use crate::content::{Body, Envelope, HistoryReceipt};
use crate::groups::apply::{self, CommitFailure};
use crate::net::NetError;
use crate::outcome::{ChangeKind, Event};
use crate::session::{Failure, Session};
use crate::store::messages::{self, State};
use crate::store::outbox::{self, Entry, Kind};
use crate::store::{chats, own};

/// A send's answer is kept for one day (D17). Give up on a message that
/// old when a temporary failure would otherwise keep it waiting.
pub(crate) const SEND_FOR: u64 = 86_400;
pub(super) const MAX_REMAKES: u32 = 5;
const REFUSAL_WAIT: u64 = 5;

#[derive(Clone, Copy)]
pub(super) enum Recovery {
    Message,
    OwnMessage,
    HistoryExpiryReceipt,
    Commit,
    RevokedAgent,
    UnconfirmedCommit,
    AcceptedOwnAdd,
}

impl Recovery {
    pub(super) fn retries_drain(self, error: &NetError) -> bool {
        matches!(error.status(), Some(429 | 503))
            || (matches!(self, Self::HistoryExpiryReceipt) && temporary_receipt_refusal(error))
    }
}

pub(super) enum Next {
    Continue,
    PassChat,
    HeldUser,
    Fail(&'static str),
    Stop,
    Drain(Recovery),
}

pub(super) struct Settled {
    pub events: Vec<Event>,
    pub queued: bool,
    pub next: Next,
}

impl Settled {
    pub(super) fn next(next: Next) -> Self {
        Self {
            next,
            events: Vec::new(),
            queued: false,
        }
    }
}

/// The optional code on a proxy's bare 409 isn't evidence of a lost race.
fn conflict(error: &NetError, code: &str) -> bool {
    error.status() == Some(409) && error.code() == Some(code)
}

pub(super) fn settle(
    session: &mut Session,
    seq: i64,
    outcome: Result<u16, NetError>,
    retry_now: u64,
) -> Result<Settled, Failure> {
    dispatch::answered(session, seq, &outcome)?;
    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok(Settled::next(Next::Continue));
    };
    let internal = own::is_delivery(session.store.conn(), &entry.chat_id)?;
    let private = internal && entry.kind == Kind::Message && entry.message_id.is_none();
    // These application ids and versions are deduplicated in SQLCipher;
    // an offline sibling still needs to reconcile them after a day.
    let retryable = private
        || entry.kind == Kind::Commit
        || unix_seconds().saturating_sub(entry.created_at) <= SEND_FOR;
    let room_to_remake = entry.remade < MAX_REMAKES && dispatch::remakeable(session, seq)?;
    // A pin with no definite answer waits for its echo or this key's answer.
    let attempted = crate::store::references::exposed(session.store.conn(), seq)?;
    let next = match (entry.kind, outcome) {
        (Kind::Message | Kind::Control | Kind::Proposal, Ok(202)) => {
            if private {
                let (queued, history) = session.save(|tx| {
                    let history = crate::store::history::outgoing::settled(tx, seq)?;
                    outbox::remove(tx, seq)?;
                    Ok((own::has_seed(tx, &entry.chat_id)?, history))
                })?;
                return Ok(Settled {
                    queued,
                    events: if history {
                        vec![Event::DevicesChanged]
                    } else {
                        Vec::new()
                    },
                    ..Settled::next(Next::Continue)
                });
            }
            let me = session.identity;
            let host = session.agent.is_some();
            let (stored, (verdict, announced), pin) = session.save(|tx| {
                let pin = crate::messages::references::accepted(tx, seq, &me)?;
                outbox::remove(tx, seq)?;
                let verdict = if host {
                    crate::agents::host::hold::settle_entry(tx, seq, true)?
                } else {
                    (None, false)
                };
                Ok((
                    activity::settle(tx, &entry, &me, State::Sent)?,
                    verdict,
                    pin,
                ))
            })?;
            let mut events = activity::events(session, entry.chat_id, stored)?;
            events.extend(crate::agents::host::hold::finish_event(verdict));
            events.extend(pin);
            return Ok(Settled {
                events,
                queued: announced,
                ..Settled::next(Next::Continue)
            });
        }
        (Kind::Message | Kind::Control | Kind::Proposal, Err(e))
            if e.is(401, "delivery_token") || conflict(&e, "group_moved_on") =>
        {
            if private && entry.epoch.is_some() && entry.plaintext.is_some() {
                if is_expiry_receipt(&entry) {
                    Next::Drain(Recovery::HistoryExpiryReceipt)
                } else if room_to_remake {
                    Next::Drain(Recovery::OwnMessage)
                } else {
                    Next::Fail("refused")
                }
            } else if !private && room_to_remake && conflict(&e, "group_moved_on") {
                Next::Drain(Recovery::Message)
            } else {
                Next::Fail("refused")
            }
        }
        (_, Err(NetError::AccessPaused)) => Next::PassChat,
        (_, Err(NetError::Unreachable)) if retryable => {
            session.save(|tx| outbox::tried(tx, seq))?;
            Next::Stop
        }
        (_, Err(e))
            if (retryable && matches!(e.status(), Some(429 | 503)))
                || (retryable && attempted && e.status().is_some_and(|status| status >= 500))
                || (private && temporary_receipt_refusal(&e) && is_expiry_receipt(&entry)) =>
        {
            defer(session, seq, &e, retry_now)?;
            Next::PassChat
        }
        (Kind::Commit, Ok(200))
            if entry
                .intent
                .as_ref()
                .is_some_and(super::commit::CommitIntent::admits_devices)
                && internal =>
        {
            Next::Drain(Recovery::AcceptedOwnAdd)
        }
        (Kind::Commit, Ok(200)) => return merge(session, &entry),
        (Kind::Commit, Err(e)) if e.is(401, "delivery_token") && entry.body.is_some() => {
            Next::Drain(Recovery::UnconfirmedCommit)
        }
        (Kind::Commit, Err(e))
            if !internal
                && conflict(&e, "revoked_agent_in_group")
                && entry
                    .intent
                    .as_ref()
                    .is_some_and(super::commit::CommitIntent::rebuildable) =>
        {
            Next::Drain(Recovery::RevokedAgent)
        }
        (Kind::Commit, Err(e))
            if room_to_remake
                && (conflict(&e, "epoch_moved_on")
                    || (entry.body.is_none() && conflict(&e, "group_moved_on")))
                && entry
                    .intent
                    .as_ref()
                    .is_some_and(super::commit::CommitIntent::rebuildable) =>
        {
            Next::Drain(Recovery::Commit)
        }
        (Kind::Commit, Err(e)) if e.status() == Some(422) => Next::Fail(match e.code() {
            Some("group_full") => "group_full",
            Some("key_package_ref") => "key_package_ref",
            Some("too_many_key_package_refs") => "too_many_key_package_refs",
            _ => "refused",
        }),
        _ => Next::Fail("refused"),
    };
    Ok(Settled::next(next))
}

fn temporary_receipt_refusal(error: &NetError) -> bool {
    matches!(error.status(), Some(408 | 500 | 502 | 504))
}

fn is_expiry_receipt(entry: &Entry) -> bool {
    entry
        .plaintext
        .as_deref()
        .and_then(|plain| Envelope::from_bytes(plain).ok())
        .is_some_and(|envelope| {
            matches!(
                envelope.body,
                Body::HistoryReceipt(HistoryReceipt { expired: true, .. })
            )
        })
}

pub(super) fn recover_own_message(
    session: &mut Session,
    seq: i64,
    recovery: Recovery,
    retry_now: u64,
) -> Result<bool, Failure> {
    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok(true);
    };
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    let group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .filter(|group| group.is_active())
        .ok_or(Failure::Mls)?;
    if entry
        .epoch
        .is_none_or(|epoch| group.epoch().as_u64() <= epoch)
    {
        if !matches!(recovery, Recovery::HistoryExpiryReceipt) {
            return Err(Failure::Mls);
        }
        // The pointer is already gone locally. Until the newer epoch is
        // visible, preserve the only replacement request and its send key.
        defer_for(session, seq, retry_now, REFUSAL_WAIT)?;
        return Ok(false);
    }
    session.save(|tx| outbox::unseal(tx, seq))?;
    Ok(true)
}

pub(super) fn merge(session: &mut Session, entry: &Entry) -> Result<Settled, Failure> {
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?.ok_or(Failure::State)?;
    let mut group = session
        .mls
        .load_group(&chat.mls_group_id)?
        .ok_or(Failure::Mls)?;
    let events = commit_apply::merge(session, &chat, &mut group, entry, None)?;
    Ok(Settled {
        events,
        queued: true,
        next: Next::Continue,
    })
}

pub(super) fn fail_entry(
    session: &mut Session,
    seq: i64,
    cause: CommitFailure<'_>,
) -> Result<(Vec<Event>, bool), Failure> {
    let Some(entry) = outbox::get(session.store.conn(), seq)? else {
        return Ok((Vec::new(), false));
    };
    let chat = chats::target_by_id(session.store.conn(), &entry.chat_id)?;
    if entry.kind == Kind::Commit
        && entry.body.is_some()
        && let Some(chat) = &chat
        && let Ok(Some(mut group)) = session.mls.load_group(&chat.mls_group_id)
        && group.is_active()
    {
        super::stage(session, |session| {
            group
                .clear_pending_commit(session.mls.storage())
                .map_err(|_| Failure::Mls)
        })?;
    }
    if chat.as_ref().is_some_and(|chat| chat.internal) {
        let (wake, history) = session.save(|tx| {
            let history =
                crate::store::history::outgoing::failed(tx, seq, unix_seconds().saturating_add(5))?;
            if history {
                outbox::remove(tx, seq)?;
            } else {
                outbox::fail(tx, seq)?;
            }
            Ok((
                entry.kind == Kind::Message && own::has_seed(tx, &entry.chat_id)?,
                history,
            ))
        })?;
        return Ok((
            if history {
                vec![Event::DevicesChanged]
            } else {
                Vec::new()
            },
            wake,
        ));
    }
    let refused_leave = entry.kind == Kind::Message
        && entry.plaintext.is_none()
        && entry.message_id.is_none()
        && chat.is_some_and(|chat| chat.state == chats::ChatState::Leaving);
    let extra = entry
        .intent
        .as_ref()
        .and_then(|intent| apply::failed_line(cause, intent));
    let me = session.identity;
    let host = session.agent.is_some();
    let (stored, proposal_failed, verdict) = session.save(|tx| {
        if refused_leave {
            outbox::delete_sealed_proposals(tx, &entry.chat_id)?;
            chats::set_state(tx, &entry.chat_id, chats::ChatState::Active)?;
            let line = messages::System::Refused {
                code: "leave_proposal".into(),
                change: ChangeKind::Remove,
            };
            let message = messages::system_line(tx, &entry.chat_id, line, unix_millis())?;
            return Ok(((Some(message), false), false, None));
        }
        outbox::fail(tx, seq)?;
        let verdict = if host {
            crate::agents::host::hold::settle_entry(tx, seq, false)?.0
        } else {
            None
        };
        let proposal_failed = match &entry.intent {
            Some(intent) => intent.fail_proposed_add(tx, &entry.chat_id)?,
            None => false,
        };
        let update = if let Some(line) = extra {
            (
                Some(messages::system_line(
                    tx,
                    &entry.chat_id,
                    line,
                    unix_millis(),
                )?),
                false,
            )
        } else {
            activity::settle(tx, &entry, &me, State::Failed)?
        };
        Ok((update, proposal_failed, verdict))
    })?;
    let mut events = activity::events(session, entry.chat_id.clone(), stored)?;
    events.extend(crate::agents::host::hold::finish_event(verdict));
    if refused_leave || proposal_failed {
        events.push(Event::MembersChanged {
            chat_id: entry.chat_id,
        });
    }
    Ok((events, false))
}

pub(super) fn defer(
    session: &mut Session,
    seq: i64,
    error: &NetError,
    retry_now: u64,
) -> Result<(), Failure> {
    defer_for(session, seq, retry_now, wait_for(error))
}

fn defer_for(session: &mut Session, seq: i64, retry_now: u64, wait: u64) -> Result<(), Failure> {
    // Round up so integer deadlines honor the full Retry-After.
    let delay = wait.saturating_add(1);
    session.save(|tx| outbox::wait(tx, seq, retry_now, delay))
}

fn wait_for(e: &NetError) -> u64 {
    // A zero delay still yields to the mailbox and avoids a hot retry loop.
    e.retry_after()
        .unwrap_or(if e.status() == Some(429) {
            1
        } else {
            REFUSAL_WAIT
        })
        .max(1)
}
