//! Receive the account's private group using its approved local delivery id
//! (ARCHITECTURE.md D5, D12; docs/guidelines/envelopes.md E2, E4).

use openmls::prelude::MlsGroup;

use super::pass;
use crate::clock::unix_millis;
use crate::device_book::evidence;
use crate::mls::Processed;
use crate::net::mailbox::{Item, Kind};
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::chats::{self, ChatState};
use crate::store::{account, outbox, own};
use crate::sync::commit_apply;

fn bound_group(session: &Session, binding: Option<&[u8]>) -> Result<Option<MlsGroup>, Failure> {
    match binding {
        Some(id) => Ok(session.mls.load_group(id)?),
        None => Ok(None),
    }
}

pub(super) fn welcome(
    session: &mut Session,
    item: &Item,
    group_id: &str,
    binding: Option<&[u8]>,
    tree: Option<&[u8]>,
    queued: &mut bool,
) -> Result<Vec<Event>, Failure> {
    if chats::by_group(session.store.conn(), group_id)?.is_some() {
        return pass(session, item.seq);
    }
    let previous = bound_group(session, binding)?;
    let Ok((staged, holds)) =
        session
            .mls
            .stage_own_welcome(&item.bytes, tree, binding, previous.as_ref())
    else {
        return pass(session, item.seq);
    };
    if chats::mls_bound_elsewhere(
        session.store.conn(),
        staged.group_context().group_id().as_slice(),
        group_id,
    )? {
        return pass(session, item.seq);
    }
    let Ok(group) = session.mls.install_welcome(staged, previous) else {
        return pass(session, item.seq);
    };
    let mls_id = group.group_id().as_slice();
    let now = session.maintenance.now();
    let subject = session.net.subject_key();
    *queued = session.save(|tx| {
        own::attach(tx, group_id, mls_id)?;
        own::project(tx, unix_millis())?;
        evidence::own_welcome(tx, group_id, &group, now, holds.as_ref())?;
        crate::history::admission::welcome(tx, &group, &subject, now)?;
        chats::set_state(tx, group_id, ChatState::Active)?;
        let queued = crate::own::activate(tx, group_id, group.members().nth(1).is_some())?;
        account::set_since(tx, item.seq)?;
        Ok(queued)
    })?;
    // The device count is known from here on (the one-copy signals).
    Ok(vec![Event::DevicesChanged])
}

pub(super) fn apply(
    session: &mut Session,
    item: &Item,
    group_id: &str,
    binding: Option<&[u8]>,
    effects: &mut super::Effects,
) -> Result<Vec<Event>, Failure> {
    let seq = item.seq;
    if item.kind == Kind::Request {
        return pass(session, seq);
    }
    let Some(mut group) = bound_group(session, binding)?.filter(MlsGroup::is_active) else {
        return pass(session, seq);
    };
    let Ok(processed) = session.mls.process_own(&mut group, &item.bytes) else {
        return pass(session, seq);
    };
    match (item.kind, processed) {
        (
            Kind::Message,
            Processed::Application {
                bytes, subject_key, ..
            },
        ) => {
            let delivery = crate::own::receive(session, seq, &bytes, &subject_key)?;
            effects.reach_dirty = delivery.reach_dirty;
            effects.approval_ready = delivery.approval_ready;
            effects.queued = delivery.queued;
            effects.history = delivery.history;
            Ok(delivery.events)
        }
        (Kind::Commit, Processed::Commit { evidence, .. }) => {
            let now = session.maintenance.now();
            let subject = session.net.subject_key();
            let (queued, devices_changed) = session.save(|tx| {
                crate::history::admission::accepted(tx, &group, &evidence, &subject, now)?;
                let changed = evidence::accepted(tx, group_id, true, &evidence, now)?;
                let queued = crate::own::activate(tx, group_id, group.members().nth(1).is_some())?;
                if !evidence.added.is_empty() {
                    crate::media::photos::enqueue(tx, group_id)?;
                }
                account::set_since(tx, seq)?;
                Ok((queued, changed))
            })?;
            effects.queued = queued;
            Ok(if devices_changed {
                vec![Event::DevicesChanged]
            } else {
                Vec::new()
            })
        }
        (Kind::Commit, Processed::Removed { evidence }) => {
            let now = session.maintenance.now();
            let subject = session.net.subject_key();
            session.save(|tx| {
                crate::history::admission::accepted(tx, &group, &evidence, &subject, now)?;
                evidence::accepted(tx, group_id, true, &evidence, now)?;
                chats::set_state(tx, group_id, ChatState::Removed)?;
                crate::own::activate(tx, group_id, false)?;
                own::park_pending(tx, group_id)?;
                outbox::fail_chat(tx, group_id)?;
                account::set_since(tx, seq)
            })?;
            Ok(vec![Event::DevicesChanged])
        }
        (Kind::Commit, Processed::OwnCommit | Processed::OwnMessage) => {
            let Some(chat) =
                chats::target_by_id(session.store.conn(), group_id)?.filter(|chat| chat.internal)
            else {
                return pass(session, seq);
            };
            match commit_apply::on_echo(session, &chat, &mut group, item)? {
                Some(events) => {
                    effects.queued = true;
                    Ok(events)
                }
                None => pass(session, seq),
            }
        }
        (Kind::Message, Processed::Proposal { .. })
        | (_, Processed::OwnMessage | Processed::Stale) => {
            session.save(|tx| account::set_since(tx, seq))?;
            Ok(Vec::new())
        }
        _ => pass(session, seq),
    }
}
