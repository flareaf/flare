//! Mailbox reset and its local system lines (delivery.md D2, D6; text.md T3).

use super::line_event;
use crate::calls::CallChanges;
use crate::clock::unix_millis;
use crate::notify::CallNotice;
use crate::outcome::Event;
use crate::session::{Failure, Session};
use crate::store::account::{self, MailboxCursor};
use crate::store::chats;
use crate::store::messages::{self, System};

fn reset(session: &mut Session) -> Result<CallChanges, Failure> {
    let now = unix_millis();
    let me = session.identity;
    session.save(|tx| {
        account::reset_mailbox(tx)?;
        let notices = CallNotice::clear_pending(tx)?;
        let ids = chats::active_group_chats(tx)?;
        let mut events = Vec::with_capacity(ids.len() + usize::from(!ids.is_empty()));
        for id in ids {
            let line = messages::system_line(tx, &id, System::Reset, now)?;
            events.push(line_event(id, &line, &me));
        }
        if !events.is_empty() {
            events.push(Event::ChatsChanged);
        }
        Ok(CallChanges { events, notices })
    })
}

pub(crate) fn reset_current(
    session: &mut Session,
    cursor: MailboxCursor,
) -> Result<Option<(MailboxCursor, CallChanges)>, Failure> {
    if account::mailbox_cursor(session.store.conn())? != cursor {
        return Ok(None);
    }
    let changes = reset(session)?;
    Ok(Some((
        account::mailbox_cursor(session.store.conn())?,
        changes,
    )))
}
