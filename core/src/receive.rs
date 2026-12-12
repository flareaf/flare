//! What one mailbox item does to the device: a Welcome becomes a chat, a
//! commit moves its group on or marks its chat removed; a message becomes
//! a stored text or a name. A reset leaves a line in every active chat.
//! The change and the place the mailbox reached are stored together, and
//! an item that cannot be read is passed, never retried for ever
//! (docs/guidelines/delivery.md D2, D6; docs/guidelines/envelopes.md E1, E4;
//! docs/guidelines/text.md T1, T2).

mod application;
mod commit;
mod own_group;
mod reset;
mod seat;
mod stranded;
mod welcome;

pub(crate) use reset::reset_current;

use crate::clock::unix_seconds;
use crate::codec::b64url;
use crate::content::{Body, Envelope};
use crate::credential::Kind;
use crate::engine::Core;
use crate::groups::legacy;
use crate::mls::{self, Processed, group_state, lowest_other_leaf};
use crate::net::mailbox::{Item, Kind as ItemKind};
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::account::MailboxCursor;
use crate::store::chats::{self, ChatState};
use crate::store::members::Names;
use crate::store::messages;
use crate::store::{account, epoch_posting, outbox, own};
use crate::sync::{commit::CommitIntent, commit_apply};

struct Author {
    sender: [u8; 32],
    subject_key: [u8; 32],
    may_post: bool,
    kind: Kind,
    epoch: u64,
}

pub(super) fn pass(session: &mut Session, seq: u64) -> Result<Vec<Event>, Failure> {
    session.mls.rollback()?;
    session.save(|tx| account::set_since(tx, seq))?;
    Ok(Vec::new())
}

/// Save an item and its cursor together, even when the item is unreadable.
fn process_item(
    session: &mut Session,
    item: &Item,
    tree: Option<&[u8]>,
    effects: &mut Effects,
    core: Option<(&Core, bool)>,
) -> Result<Vec<Event>, Failure> {
    let seq = item.seq;
    let passed = |session: &mut Session| pass(session, seq);
    if item.kind == ItemKind::Request {
        return crate::requests::received(session, item);
    }
    if item.kind == ItemKind::Seat {
        return seat::received(session, item, effects);
    }
    let Some(group_id) = item.group_id.as_deref() else {
        return passed(session);
    };
    if session.agent.is_none()
        && let Some(binding) = own::approved(session.store.conn(), group_id)?
    {
        return if item.kind == ItemKind::Welcome {
            own_group::welcome(
                session,
                item,
                group_id,
                binding.as_deref(),
                tree,
                &mut effects.queued,
            )
        } else {
            own_group::apply(session, item, group_id, binding.as_deref(), effects)
        };
    }
    if item.kind == ItemKind::Welcome {
        return welcome::apply(session, item, group_id, tree);
    }
    let Some(chat) = chats::by_group(session.store.conn(), group_id)? else {
        return passed(session);
    };
    if matches!(chat.state, ChatState::Removed | ChatState::Superseded) {
        return passed(session);
    }
    let Some(mut group) = session.mls.load_group(&chat.mls_group_id)? else {
        return passed(session);
    };
    let old = (matches!(chat.kind, ChatKind::Group | ChatKind::Agent)
        && item.kind == ItemKind::Commit)
        .then(|| group_state(&group))
        .flatten();
    let group_epoch = group.epoch().as_u64();
    let me = session.identity;
    let legacy_chat = chat.kind == ChatKind::Person && mls::is_legacy(&group).unwrap_or(false);
    let refs = if legacy_chat && item.kind == ItemKind::Commit {
        legacy::authenticated_refs(session, &chat, &group)?
    } else {
        None
    };
    let done = item.kind == ItemKind::Commit
        && crate::engagement::both_done(session.store.conn(), &chat.mls_group_id)?;
    let processed =
        match session
            .mls
            .process_with_legacy_refs(&mut group, &item.bytes, refs.as_ref(), done)
        {
            Ok(processed) => processed,
            Err(_) if item.kind == ItemKind::Commit => {
                return crate::engagement::refused(session, &chat, &item.bytes, seq);
            }
            Err(_) => return passed(session),
        };
    match (item.kind, processed) {
        (
            ItemKind::Message,
            Processed::Application {
                bytes,
                sender,
                subject_key,
                may_post,
                epoch,
                kind,
            },
        ) => {
            // A stranded direct can only receive its old-epoch history.
            if chat.state == ChatState::Stranded && epoch == group_epoch {
                return passed(session);
            }
            let Ok(envelope) = Envelope::from_bytes(&bytes) else {
                session.save(|tx| account::set_since(tx, seq))?;
                return Ok(Vec::new());
            };
            if matches!(&envelope.body, Body::CallSignal(_)) {
                if let Some((core, live)) = core.filter(|_| epoch == group_epoch) {
                    effects.live_calls = live;
                    let incoming = crate::calls::Incoming {
                        sender,
                        subject: subject_key,
                        kind,
                        seq,
                        envelope,
                    };
                    return core.receive_call(session, &chat, &group, incoming, effects);
                }
                return passed(session);
            }
            let may_post = if epoch == group_epoch {
                may_post
            } else if matches!(chat.kind, ChatKind::Group | ChatKind::Agent) {
                epoch_posting::may_post(session.store.conn(), &chat.id, epoch, &sender, kind)?
            } else {
                sender == me
                    || kind == Kind::Agent
                    || chat.peer_identity.as_deref() == Some(sender.as_slice())
            };
            let author = Author {
                sender,
                subject_key,
                may_post,
                kind,
                epoch,
            };
            application::apply(session, chat, &group, seq, envelope, author, effects)
        }
        (ItemKind::Commit, Processed::Removed { evidence }) => {
            commit::removed(session, &chat, seq, &evidence)
        }
        (
            ItemKind::Commit,
            Processed::Commit {
                committer,
                left,
                welcomed,
                evidence,
            },
        ) => commit::apply(
            session,
            &chat,
            &group,
            commit::Incoming {
                seq,
                previous_epoch: group_epoch,
                previous_state: old.as_ref(),
                legacy: legacy_chat,
                committer,
                left: &left,
                welcomed,
                evidence: &evidence,
            },
            effects,
        ),
        (ItemKind::Message, Processed::AgentProposed(proposal))
            if chat.state == ChatState::Active =>
        {
            session.save(|tx| {
                crate::agents::proposal_delivery::received(tx, &chat.id, group_epoch, &proposal)?;
                account::set_since(tx, seq)
            })?;
            Ok(Vec::new())
        }
        (
            ItemKind::Message,
            Processed::Proposal {
                self_remove,
                repeated,
                sender,
            },
        ) => {
            effects.queued = self_remove
                && chat.kind == ChatKind::Group
                && (repeated
                    || lowest_other_leaf(&group, &sender) == Some(group.own_leaf_index().u32()));
            session.save(|tx| {
                if effects.queued {
                    outbox::queue_intent(
                        tx,
                        &chat.id,
                        &CommitIntent::Leave {
                            member: b64url(&sender),
                        },
                        unix_seconds(),
                    )?;
                }
                account::set_since(tx, seq)
            })?;
            Ok(Vec::new())
        }
        (ItemKind::Commit, Processed::OwnCommit | Processed::OwnMessage) => {
            effects.upgrade = legacy_chat;
            match commit_apply::on_echo(session, &chat, &mut group, item)? {
                Some(events) => {
                    effects.queued = true;
                    Ok(events)
                }
                None => passed(session),
            }
        }
        (_, Processed::OwnMessage | Processed::Stale) => {
            effects.upgrade = legacy_chat && item.kind == ItemKind::Commit;
            // Our own message's echo settles a pin that got no definite answer.
            let (me, bytes) = (session.identity, &item.bytes);
            session.save(|tx| {
                account::set_since(tx, seq)?;
                let echo = crate::messages::references::echoed(tx, &chat.id, bytes, &me)?;
                Ok(echo.into_iter().collect())
            })
        }
        // A commit mailed as application data was not ordered by the cell.
        _ => passed(session),
    }
}

fn line_event(chat_id: String, line: &messages::Stored, me: &[u8; 32]) -> Event {
    Event::MessagesChanged {
        chat_id,
        messages: vec![crate::chats::message(line, &Names::new(), me)],
    }
}

pub(crate) enum Applied {
    Obsolete,
    Replay,
    New(Vec<Event>, Effects),
}

#[derive(Default)]
pub(crate) struct Effects {
    pub queued: bool,
    pub upgrade: bool,
    pub reach_dirty: bool,
    pub approval_ready: bool,
    pub history: bool,
    pub agent_activity: bool,
    pub host_refill: bool,
    pub host_files: bool,
    pub edited_message: bool,
    pub live_calls: bool,
    pub calls: Vec<crate::notify::CallNotice>,
    /// Core's media offer when this item is applied: a received link
    /// preview keeps its image only while it is on (envelopes.md E11).
    #[cfg(feature = "private-link-previews")]
    pub media: bool,
}

pub(crate) fn apply(
    session: &mut Session,
    cursor: MailboxCursor,
    item: &Item,
    tree: Option<&[u8]>,
    core: Option<(&Core, bool)>,
) -> Result<Applied, Failure> {
    let current = account::mailbox_cursor(session.store.conn())?;
    if current.generation != cursor.generation {
        return Ok(Applied::Obsolete);
    }
    if current.since.is_some_and(|since| item.seq <= since) {
        return Ok(Applied::Replay);
    }
    let mut effects = Effects::default();
    #[cfg(feature = "private-link-previews")]
    {
        effects.media = core.is_some_and(|(core, _)| core.media_known());
    }
    let events = process_item(session, item, tree, &mut effects, core)?;
    Ok(Applied::New(events, effects))
}

/// Avoid opening a replay's package or fetching for a stale sequence space.
pub(crate) fn pending_welcome(
    session: &Session,
    cursor: MailboxCursor,
    item: &Item,
) -> Result<bool, Failure> {
    let current = account::mailbox_cursor(session.store.conn())?;
    if current.generation != cursor.generation
        || current.since.is_some_and(|since| item.seq <= since)
    {
        return Ok(false);
    }
    let Some(group_id) = item.group_id.as_deref() else {
        return Ok(false);
    };
    if own::approved(session.store.conn(), group_id)?.is_some() {
        return Ok(chats::by_group(session.store.conn(), group_id)?.is_none());
    }
    match chats::by_group(session.store.conn(), group_id)? {
        Some(chat) => Ok(!welcome::ignore(session, &chat)?),
        None => Ok(true),
    }
}
#[cfg(test)]
#[path = "receive_tests.rs"]
mod tests;
