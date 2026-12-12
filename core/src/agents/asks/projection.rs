//! Ask cards and Needs you use only bridge-safe display data, with this
//! device's choice for a settled tally (docs/guidelines/envelopes.md E2, E3;
//! docs/guidelines/app.md F2, F3, F6).

use rusqlite::Connection;

use super::super::activity_outcome::{AskAnswerView, AskView, Audience, NeedsYouItem};
use super::super::agent_panel;
use crate::outcome::{CardKind, ChatKind, Message};
use crate::store::asks as rows;
use crate::store::chats::{Chat, ChatState};
use crate::store::members::{self, Names};
use crate::store::messages::Stored;
use crate::store::{StoreError, card_display, contacts};

const NEEDS_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

pub(super) fn view_of(chat: &Chat, id: &str, question: String, options: Vec<String>) -> AskView {
    AskView {
        ask_id: id.to_owned(),
        question,
        options,
        // This kind is projected only from the MLS-validated sponsor room.
        audience: if chat.kind == ChatKind::Agent {
            Audience::You
        } else {
            Audience::Group
        },
        answers: Vec::new(),
        mine: None,
        detail: None,
    }
}

/// The one Ask projection, for pages and live events alike: the tally,
/// this person's choice and, while it may be minimized, this device's
/// choice for the tally.
pub(super) fn with_answers(
    conn: &Connection,
    chat: &Chat,
    id: &str,
    me: &[u8; 32],
    ask: rows::Ask,
) -> Result<AskView, StoreError> {
    let compactable = compactable(conn, chat, id, &ask.asker, me)?;
    let mut view = view_of(chat, id, ask.question, ask.options);
    rows::each_answer(conn, &chat.id, id, me, |answer| {
        if answer.mine {
            view.mine = Some(answer.option);
        }
        view.answers.push(AskAnswerView {
            name: answer.name,
            option: answer.option,
        });
    })?;
    if compactable {
        view.detail = card_display::detail(conn, &chat.id, id, CardKind::Ask)?;
    }
    Ok(view)
}

pub(crate) fn view(
    conn: &Connection,
    chat: &Chat,
    id: &str,
    me: &[u8; 32],
) -> Result<Option<AskView>, StoreError> {
    rows::get(conn, &chat.id, id)?
        .map(|ask| with_answers(conn, chat, id, me, ask))
        .transpose()
}

/// Whether this person may minimize the ask's tally on this device: a
/// group's question someone else asked, which they answered and the chat
/// confirmed. Their own open question, an unanswered one, an answer still
/// sending or one that failed, and a sponsor room's prompt never are.
pub(crate) fn compactable(
    conn: &Connection,
    chat: &Chat,
    id: &str,
    asker: &[u8; 32],
    me: &[u8; 32],
) -> Result<bool, StoreError> {
    Ok(chat.kind != ChatKind::Agent && asker != me && rows::settled_mine(conn, &chat.id, id, me)?)
}

fn since(now: u64) -> u64 {
    now.saturating_sub(NEEDS_WINDOW_MS)
}

pub(crate) fn needing(
    conn: &Connection,
    me: &[u8; 32],
    now: u64,
    limit: usize,
    after: i64,
) -> Result<Vec<NeedsYouItem>, StoreError> {
    Ok(rows::needing(conn, me, since(now), now, limit, after)?
        .into_iter()
        .map(|row| NeedsYouItem::Ask {
            ask_id: row.id,
            chat_id: row.chat_id,
            from_name: row.from_name,
            from_agent: row.from_agent,
            question: row.question,
            options: row.options,
            at: row.at,
        })
        .collect())
}

pub(super) fn needs_me(chat: &Chat, mine: bool, at: u64, now: u64) -> bool {
    chat.state == ChatState::Active && !chat.internal && !mine && (since(now)..=now).contains(&at)
}

pub(super) fn render(
    conn: &Connection,
    chat: &Chat,
    me: &[u8; 32],
    stored: &Stored,
    view: AskView,
    from_agent: bool,
) -> Result<Message, StoreError> {
    let mut message = crate::chats::message(stored, &Names::new(), me);
    if let (Some(key), Some(from)) = (stored.message.sender, &mut message.sender) {
        if from_agent {
            if let Some(badge) = agent_panel::historical_badge(conn, chat, me, &key)? {
                from.name = Some(badge.label.clone());
                from.agent = Some(Box::new(badge));
            } else {
                from.name = members::name(conn, &chat.id, &key)?;
            }
        } else if chat.kind == ChatKind::Person && chat.peer_identity.as_deref() == Some(&key[..]) {
            from.name = chat.name.clone().or_else(|| chat.name_from_invite.clone());
        } else {
            from.name = members::name(conn, &chat.id, &key)?;
            if from.name.is_none() {
                from.name = contacts::row_by_identity(conn, &key)?.and_then(|contact| contact.name);
            }
        }
    }
    message.ask = Some(Box::new(view));
    crate::messages::references::mark_pinned(
        conn,
        &chat.id,
        me,
        std::slice::from_mut(&mut message),
        crate::clock::unix_millis(),
    )?;
    Ok(message)
}
