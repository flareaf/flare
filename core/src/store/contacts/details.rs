//! Contact card facts read only from the encrypted local store
//! (ARCHITECTURE.md §4, D11; docs/guidelines/envelopes.md E2–E3; wireframe 3.6).

use rusqlite::{CachedStatement, Connection, OptionalExtension};

use super::{FIELDS, LISTED, StoreError, contact};
use crate::outcome::{ContactDetails, Verification};
use crate::store::read_optional_uint;

pub(crate) fn details_by_id(
    conn: &Connection,
    id: &str,
) -> Result<Option<ContactDetails>, StoreError> {
    let row = conn
        .prepare_cached(&format!(
            "SELECT {FIELDS}, identity, verified_at, auto_verified_at
             FROM contacts WHERE id = ?1 AND {LISTED}"
        ))?
        .query_row([id], |row| {
            let contact = contact(row)?;
            let verified_at = match contact.verification {
                Verification::Verified => read_optional_uint(row, 11)?,
                Verification::Automatic => read_optional_uint(row, 12)?,
                Verification::Unverified | Verification::Changed => None,
            };
            Ok((contact, row.get::<_, [u8; 32]>(10)?, verified_at))
        })
        .optional()?;
    let Some((contact, identity, verified_at)) = row else {
        return Ok(None);
    };
    let history = SharedHistory::prepare(conn)?.read(&identity, contact.chat_id.as_deref())?;
    Ok(Some(ContactDetails::Ok {
        handle: contact.handle.clone(),
        moved_handle: contact.moved_handle.clone(),
        contact,
        verified_at,
        talked_since: history.talked_since,
        groups_in_common: history.groups_in_common,
    }))
}

/// The candidate scan borrows these statements across the whole contact list.
pub(crate) struct SharedHistory<'conn> {
    talked: CachedStatement<'conn>,
    common: CachedStatement<'conn>,
}

pub(crate) struct History {
    pub talked_since: Option<u64>,
    pub groups_in_common: Vec<String>,
}

impl<'conn> SharedHistory<'conn> {
    pub(crate) fn prepare(conn: &'conn Connection) -> Result<Self, StoreError> {
        Ok(Self {
            talked: conn.prepare_cached(
                "SELECT min(at) FROM messages WHERE chat_id = ?1 AND system IS NULL",
            )?,
            common: conn.prepare_cached(
                "SELECT c.name FROM members m JOIN chats c ON c.id = m.chat_id
                 WHERE m.identity = ?1 AND m.kind = 'person' AND m.left_at IS NULL
                   AND c.kind = 'group' AND c.state IN ('active', 'leaving') AND c.name IS NOT NULL
                 ORDER BY c.name COLLATE NOCASE, c.id",
            )?,
        })
    }

    pub(crate) fn read(
        &mut self,
        identity: &[u8; 32],
        chat_id: Option<&str>,
    ) -> Result<History, StoreError> {
        let talked_since = match chat_id {
            Some(id) => self
                .talked
                .query_row([id], |row| read_optional_uint(row, 0))?,
            None => None,
        };
        let groups_in_common = self
            .common
            .query_map([identity], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(History {
            talked_since,
            groups_in_common,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::expect_used)]
    fn shared_history_uses_messages_and_current_group_membership() -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        crate::store::schema::migrate(&mut conn)?;
        conn.execute_batch(
            "INSERT INTO chats (id, mls_group_id, name, kind, state, created_at, updated_at)
             VALUES ('direct', X'01', 'Ben', 'person', 'active', 1, 1),
                    ('zebra', X'02', 'Zebra', 'group', 'active', 1, 1),
                    ('alpha', X'03', 'alpha', 'group', 'active', 1, 1),
                    ('removed', X'04', 'Removed', 'group', 'removed', 1, 1),
                    ('left', X'05', 'Left', 'group', 'active', 1, 1);
             INSERT INTO messages (chat_id, id, mine, text, at, state, system)
             VALUES ('direct', 'later', 0, 'World', 2000, 'received', NULL),
                    ('direct', 'first', 1, 'Hello', 1000, 'sent', NULL),
                    ('alpha', 'earlier', 0, 'Group hello', 500, 'received', NULL);",
        )
        .expect("insert contact history fixture conversations and messages");
        crate::store::messages::system_line(
            &conn,
            "direct",
            crate::store::messages::System::Rejoined,
            1,
        )?;
        let identity = [2_u8; 32];
        conn.execute(
            "INSERT INTO members (chat_id, identity, kind, admin, left_at)
             SELECT id, ?1, 'person', 0, CASE WHEN id = 'left' THEN 1 END FROM chats",
            [identity],
        )
        .expect("insert contact history fixture roster");
        let mut history = SharedHistory::prepare(&conn)?;
        let facts = history.read(&identity, Some("direct"))?;
        assert_eq!(facts.talked_since, Some(1000));
        assert_eq!(facts.groups_in_common, ["alpha", "Zebra"]);
        Ok(())
    }
}
