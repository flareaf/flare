//! Device-local call timeline and presentation, never telemetry
//! (app.md F4; text.md T3; wireframe 2.6).

use rusqlite::Connection;

use super::state::Call;
use super::wire::FRESH_MS;
use crate::notify::CallNotice;
use crate::outcome::{CallDirection, CallStateView, EndReason, Event};
use crate::store::{
    StoreError, calls,
    members::Names,
    messages::{self, System},
};

pub(super) fn line_for(call: &Call, reason: EndReason, by_me: bool, at: u64) -> Option<System> {
    let video = call.video;
    Some(match reason {
        EndReason::AnsweredElsewhere => return None,
        EndReason::Missed if call.direction == CallDirection::Out => System::CallNoAnswer { video },
        EndReason::Missed | EndReason::HungUp if call.state == CallStateView::RingingIn => {
            System::CallMissed { video }
        }
        EndReason::Declined => System::CallDeclined { by_me },
        EndReason::HungUp => System::CallEnded {
            video,
            seconds: call
                .connected_at
                .map_or(0, |since| at.saturating_sub(since) / 1000),
        },
        EndReason::Missed | EndReason::Failed | EndReason::Busy | EndReason::Unreachable => {
            System::CallFailed
        }
    })
}

pub(super) fn retire(
    conn: &Connection,
    chat: &str,
    id: &str,
    now: u64,
) -> Result<bool, StoreError> {
    calls::close(conn, chat, id, now, now.saturating_add(2 * FRESH_MS))
}

#[derive(Default)]
pub(crate) struct Changes {
    pub events: Vec<Event>,
    pub notices: Vec<CallNotice>,
}

impl Changes {
    pub fn append(&mut self, other: Self) {
        self.events.extend(other.events);
        self.notices.extend(other.notices);
    }
}

pub(super) fn record(
    conn: &Connection,
    entry: (&str, &str),
    line: Option<System>,
    now: u64,
    at: u64,
    me: &[u8; 32],
) -> Result<Changes, StoreError> {
    let (chat, id) = entry;
    let presented = retire(conn, chat, id, now)?;
    let mut changes = Changes::default();
    match &line {
        Some(System::CallMissed { video }) => changes
            .notices
            .push(CallNotice::missed(chat, id, *video, presented)),
        _ if presented => changes
            .notices
            .push(CallNotice::dismiss(chat.to_owned(), id.to_owned())),
        _ => (),
    }
    if let Some(line) = line {
        let row = messages::system_line(conn, chat, line, at)?;
        changes.events = vec![
            Event::MessagesChanged {
                chat_id: chat.to_owned(),
                messages: vec![crate::chats::message(&row, &Names::new(), me)],
            },
            Event::ChatsChanged,
        ];
    }
    Ok(changes)
}
