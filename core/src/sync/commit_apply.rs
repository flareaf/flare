//! An accepted own commit settles once, from its HTTP success or its
//! exact copy in the ordered mailbox (D2, D9, D15–D17; envelopes E2).

use openmls::prelude::MlsGroup;
use serde::Deserialize;

use super::commit::CommitIntent;
use crate::clock::unix_seconds;
use crate::codec::unb64url;
use crate::device_book::evidence;
use crate::groups::{apply, build};
use crate::mls::{CommitLeaves, group_state, voluntary};
use crate::net::mailbox::Item;
use crate::outcome::{ChatKind, Event};
use crate::session::{Failure, Session};
use crate::store::chats::Chat;
use crate::store::outbox::{self, Entry};
use crate::store::{account, epoch_posting, legacy_refs};

pub(crate) fn on_echo(
    session: &mut Session,
    chat: &Chat,
    group: &mut MlsGroup,
    item: &Item,
) -> Result<Option<Vec<Event>>, Failure> {
    #[derive(Deserialize)]
    struct Echo {
        commit: String,
    }

    let Some(entry) = outbox::prepared_commit(session.store.conn(), &chat.id)? else {
        return Ok(None);
    };
    if entry.epoch != Some(group.epoch().as_u64())
        || entry
            .body
            .as_deref()
            .and_then(|body| serde_json::from_slice::<Echo>(body).ok())
            .and_then(|echo| unb64url(&echo.commit))
            .is_none_or(|bytes| bytes != item.bytes)
    {
        return Ok(None);
    }
    merge(session, chat, group, &entry, Some(item.seq)).map(Some)
}

pub(crate) fn merge(
    session: &mut Session,
    chat: &Chat,
    group: &mut MlsGroup,
    entry: &Entry,
    since: Option<u64>,
) -> Result<Vec<Event>, Failure> {
    let pending = group.pending_commit().ok_or(Failure::Mls)?;
    let evidence = CommitLeaves::pending(group, pending)?;
    let welcomed = chat.internal && !evidence.added.is_empty();
    let me = session.me();
    let person = session.agent.is_none();
    let presentation = if chat.internal {
        session.mls.check_pending_own(group)?;
        None
    } else {
        let old = group_state(group);
        let epoch = group.epoch().as_u64();
        let left = voluntary(group, pending)?;
        Some((old, epoch, left))
    };
    let (peer_present, profile) = super::stage(session, |session| {
        session.mls.merge(group)?;
        let peer_present = (!chat.internal && chat.kind == ChatKind::Person)
            .then(|| apply::direct_peer(chat, group, &session.identity))
            .transpose()?;
        let profile = (person && presentation.is_some() && peer_present != Some(false))
            .then(|| crate::profile::announce(session.store.conn()))
            .transpose()?;
        Ok((peer_present, profile))
    })?;
    let now = session.maintenance.now();
    let device = session.net.subject_key();
    let own_leaf = chat.internal.then_some(device);
    session.save(|tx| {
        if let Some(subject) = own_leaf {
            crate::history::admission::accepted(tx, group, &evidence, &subject, now)?;
        }
        let devices_changed =
            person && evidence::accepted(tx, &chat.id, chat.internal, &evidence, now)?;
        outbox::finish_intent(tx, entry.seq, entry.intent.as_ref())?;
        if !chat.internal {
            outbox::unpark(tx, &chat.id, group.epoch().as_u64())?;
            crate::agents::proposal_delivery::merged(tx, chat, group, &device)?;
        }
        let direct_events = peer_present
            .map(|present| apply::refresh_direct(tx, &me, chat, present))
            .transpose()?;
        if let Some(intent) = &entry.intent {
            build::continue_remove(tx, &chat.id, group, intent)?;
            build::continue_add(tx, &chat.id, group, intent)?;
            if matches!(intent, CommitIntent::UpgradeDirect) {
                legacy_refs::clear(tx, &chat.id)?;
            }
        }
        let mut events = if let Some((old, epoch, left)) = presentation {
            if let Some(old) = &old {
                epoch_posting::remember(tx, &chat.id, epoch, old)?;
            }
            let events = if let Some(mut direct_events) = direct_events {
                direct_events.extend(apply::refresh_direct_agents(
                    tx,
                    &me,
                    chat,
                    group,
                    Some(me),
                )?);
                direct_events
            } else {
                apply::refresh(tx, &me, chat, group, Some(&me), &left, old.as_ref())?
            };
            if let Some(profile) = &profile {
                outbox::queue_message(tx, &chat.id, None, profile, unix_seconds())?;
                if !evidence.added.is_empty() {
                    crate::media::photos::enqueue(tx, &chat.id)?;
                }
            }
            events
        } else {
            crate::own::activate(tx, &chat.id, group.members().nth(1).is_some())?;
            if welcomed {
                crate::own::seed_state(tx, &chat.id)?;
                crate::media::photos::enqueue(tx, &chat.id)?;
            }
            Vec::new()
        };
        if !chat.internal {
            events.extend(crate::groups::joined_events(tx, chat, &me, &evidence)?);
            events.extend(crate::engagement::committed(tx, chat, group)?);
        }
        if let Some(since) = since {
            account::set_since(tx, since)?;
        }
        if !chat.internal && events.is_empty() {
            events.push(Event::ChatsChanged);
        }
        if devices_changed {
            events.push(Event::DevicesChanged);
        }
        Ok(events)
    })
}
