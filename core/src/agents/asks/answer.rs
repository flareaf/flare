//! Local, synchronized and authenticated notification answers by exact ask,
//! and the card repainted when one changes whether its tally may be
//! minimized here (docs/guidelines/envelopes.md E1–E4; app.md F2, F3;
//! wireframe 7.5).

use rusqlite::Connection;

use super::projection::{compactable, with_answers};
use super::{Author, needs_me, render, timeline};
use crate::clock::unix_seconds;
use crate::content::{Body, Envelope};
use crate::outcome::Event;
use crate::store::{StoreError, asks as rows, chats::Chat, messages, outbox};

#[derive(Clone, Copy)]
pub(crate) enum AnswerSource<'a> {
    Local,
    Notification {
        options: &'a [String],
        foreground: fn() -> bool,
    },
    Received,
}

pub(super) fn answer(
    conn: &Connection,
    chat: &Chat,
    author: Author<'_>,
    ask_id: &str,
    option: u32,
    now: u64,
    source: AnswerSource<'_>,
) -> Result<Option<Vec<Event>>, StoreError> {
    let Some(ask) = rows::get(conn, &chat.id, ask_id)? else {
        return Ok(None);
    };
    if option as usize >= ask.options.len() {
        return Ok(None);
    }
    let prior = rows::prior(conn, &chat.id, ask_id, author.key, author.is_agent)?;
    let from_me = !ask.from_agent && &ask.asker == author.me;
    let notified_row = if let AnswerSource::Notification {
        options,
        foreground,
    } = source
    {
        if prior.is_some() || ask.options != options || !needs_me(chat, from_me, ask.at, now) {
            return Ok(None);
        }
        let Some(stored) = messages::get(conn, &chat.id, ask_id)?.filter(|stored| {
            !stored.message.retracted && stored.message.expires_at.is_none_or(|at| at > now)
        }) else {
            return Ok(None);
        };
        if !crate::notify::actions_allowed(conn, ask.from_agent, foreground)? {
            return Ok(None);
        }
        Some(stored)
    } else {
        None
    };
    let local = !matches!(source, AnswerSource::Received);
    let sent_at = if local {
        prior
            .as_ref()
            .map_or(now, |answer| now.max(answer.sent_at + 1))
    } else {
        author.at
    };
    let mine = author.mine();
    let answer = rows::Answer {
        option,
        sent_at,
        event_id: author.id,
    };
    let version = answer.version();
    // Whether this person may minimize the tally, before this vote is kept.
    let compactable_before = compactable(conn, chat, ask_id, &ask.asker, author.me)?;
    let visible = prior
        .as_ref()
        .is_none_or(|prior| version >= prior.version() && prior.option != option);
    let journaled = if local {
        rows::queue_answer(conn, &chat.id, ask_id, author.key, &answer)?;
        let wire = Envelope::new(
            answer.event_id,
            sent_at,
            Body::AskAnswer {
                ask: ask_id.to_owned(),
                option,
            },
        );
        let bytes = wire.to_bytes().map_err(|_| StoreError::Db)?;
        outbox::queue_message(conn, &chat.id, None, &bytes, unix_seconds())?;
        false
    } else {
        if !rows::answer(conn, &chat.id, ask_id, author.key, author.is_agent, &answer)? {
            return Ok(None);
        }
        author.on_host
            && crate::store::host_activity::answer(
                conn,
                crate::store::host_activity::Answer {
                    chat_id: &chat.id,
                    ask_id,
                    event_id: &answer.event_id,
                    sender: author.key,
                    from_agent: author.is_agent,
                    me: author.me,
                    option,
                    at: sent_at,
                },
            )?
    };
    // A shared answer can update the fallback under a newer pending answer,
    // and a newer version of the same choice can defeat stale messages.
    // Neither changes the visible choice; the card repaints only when it
    // changed whether the tally may be minimized here, such as a linked
    // device confirming the same choice this device still has pending.
    if !visible
        && !journaled
        && compactable(conn, chat, ask_id, &ask.asker, author.me)? == compactable_before
    {
        return Ok(Some(Vec::new()));
    }
    let settled = mine && prior.is_none() && needs_me(chat, from_me, ask.at, now);
    let stored = match notified_row {
        Some(stored) => stored,
        None => messages::get(conn, &chat.id, ask_id)?.ok_or(StoreError::Db)?,
    };
    let from_agent = ask.from_agent;
    let view = with_answers(conn, chat, ask_id, author.me, ask)?;
    let message = render(conn, chat, author.me, &stored, view, from_agent)?;
    let mut events = vec![timeline(chat, message)];
    if settled {
        events.push(Event::NeedsYouChanged);
    }
    Ok(Some(events))
}
