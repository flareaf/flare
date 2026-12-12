//! Contacts as the device keeps them: who, the token minted for them and
//! theirs for me, inside SQLCipher (docs/guidelines/envelopes.md E2;
//! ARCHITECTURE.md §7).

mod details;
mod grants;
pub(crate) mod handles;
pub(crate) mod requests;
pub(crate) mod shared;

pub(crate) use details::{SharedHistory, details_by_id};
pub(crate) use grants::{
    ReachRow, has_unbound, mark_reach_capacity, observe_grant, pending, reach_by_id, reach_due,
    retire_legacy, saved_grant, set_reach_sent, unsent_chat,
};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::StoreError;
use crate::contacts::member_id;
use crate::outcome::{Contact, Verification};

const FIELDS: &str = "id, name, chat_id, reach IS NOT NULL, blocked OR reach_suspended,
    coalesce(identity = verified_key, 0), auto_verified_at IS NOT NULL, changed_key IS NOT NULL,
    coalesce(handle, handle_hint), moved_handle";
const LISTED: &str =
    "removed = 0 AND (name IS NOT NULL OR chat_id IS NOT NULL OR reach IS NOT NULL)";

fn contact(row: &Row<'_>) -> rusqlite::Result<Contact> {
    Ok(Contact {
        id: row.get(0)?,
        name: row.get(1)?,
        chat_id: row.get(2)?,
        reachable: row.get(3)?,
        blocked: row.get(4)?,
        verification: Verification::for_contact(row.get(5)?, row.get(6)?, row.get(7)?),
        handle: row.get(8)?,
        moved_handle: row.get(9)?,
    })
}

pub fn listed(conn: &Connection) -> Result<Vec<Contact>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {FIELDS} FROM contacts WHERE {LISTED} ORDER BY name COLLATE NOCASE, id"
    ))?;
    let rows = statement.query_map([], contact)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn by_id(conn: &Connection, id: &str) -> Result<Option<Contact>, StoreError> {
    Ok(conn
        .query_row(
            &format!("SELECT {FIELDS} FROM contacts WHERE id = ?1 AND {LISTED}"),
            [id],
            contact,
        )
        .optional()?)
}

/// A device-local acknowledgment, never an update to the contact's proof.
pub(crate) fn set_changed_seen(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn.execute(
        &format!(
            "UPDATE contacts SET changed_seen = changed_key IS NOT NULL WHERE id = ?1 AND {LISTED}"
        ),
        [id],
    )? != 0)
}

pub(crate) struct ContactRow {
    pub id: String,
    pub identity: [u8; 32],
    pub name: Option<String>,
    pub chat_id: Option<String>,
    pub reach: Option<String>,
    pub blocked: bool,
    pub verified_key: Option<Vec<u8>>,
    pub auto_verified: bool,
    pub key_changed: bool,
}

const ROW_FIELDS: &str = "id, identity, name, chat_id, reach, blocked OR reach_suspended,
    verified_key, auto_verified_at IS NOT NULL, changed_key IS NOT NULL";

fn raw(row: &Row<'_>) -> rusqlite::Result<ContactRow> {
    Ok(ContactRow {
        id: row.get(0)?,
        identity: row.get(1)?,
        name: row.get(2)?,
        chat_id: row.get(3)?,
        reach: row.get(4)?,
        blocked: row.get(5)?,
        verified_key: row.get(6)?,
        auto_verified: row.get(7)?,
        key_changed: row.get(8)?,
    })
}

pub(crate) fn row_by_id(conn: &Connection, id: &str) -> Result<Option<ContactRow>, StoreError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {ROW_FIELDS} FROM contacts WHERE id = ?1 AND {LISTED}"
        ))?
        .query_row([id], raw)
        .optional()?)
}

pub(crate) fn row_by_identity(
    conn: &Connection,
    identity: &[u8; 32],
) -> Result<Option<ContactRow>, StoreError> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {ROW_FIELDS} FROM contacts WHERE identity = ?1 AND {LISTED}"
        ))?
        .query_row([identity], raw)
        .optional()?)
}

pub(crate) fn rows(conn: &Connection) -> Result<Vec<ContactRow>, StoreError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {ROW_FIELDS} FROM contacts WHERE {LISTED} ORDER BY name COLLATE NOCASE, id"
    ))?;
    Ok(statement.query_map([], raw)?.collect::<Result<_, _>>()?)
}

pub(crate) fn set_verified(
    conn: &Connection,
    id: &str,
    key: &[u8; 32],
    at: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET verified_key = ?2, verified_at = ?3 WHERE id = ?1 AND identity = ?2 AND removed = 0",
        params![id, key, at as i64],
    )?;
    Ok(())
}

pub(crate) fn clear_verified(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET verified_key = NULL, verified_at = NULL WHERE id = ?1",
        [id],
    )?;
    Ok(())
}

/// Adopt older active person chats. If there are two with the same peer,
/// prefer the latest; `remember` keeps the contact that was already chosen.
pub fn adopt_chats(conn: &Connection) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT c.peer_identity, c.id FROM chats c
         WHERE c.peer_identity IS NOT NULL AND c.group_id IS NOT NULL AND c.state = 'active'
           AND NOT EXISTS (SELECT 1 FROM contacts k WHERE k.identity = c.peer_identity)
         ORDER BY c.created_at DESC, c.id",
    )?;
    let chats = statement
        .query_map([], |row| {
            Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (peer, id) in chats {
        remember(conn, &peer, &id)?;
    }
    Ok(())
}

/// Insert, without replacing a contact whose chat, tokens or flags we know.
pub fn remember(conn: &Connection, identity: &[u8; 32], chat_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO contacts (id, identity, name, chat_id, created_at)
         SELECT ?1, ?2, name, id, created_at FROM chats WHERE id = ?3
         ON CONFLICT(identity) DO NOTHING",
        params![member_id(identity), identity.as_slice(), chat_id],
    )?;
    Ok(())
}

pub fn set_chat(conn: &Connection, identity: &[u8; 32], chat_id: &str) -> Result<(), StoreError> {
    remember(conn, identity, chat_id)?;
    // The old chat may have died before its queued reach was delivered.
    conn.execute(
        "UPDATE contacts SET chat_id = ?2, reach_sent = 0
         WHERE identity = ?1 AND chat_id IS NOT ?2",
        params![identity.as_slice(), chat_id],
    )?;
    Ok(())
}

/// A stranded direct's queued reach grant may have been abandoned.
pub(crate) fn reset_chat_reach(conn: &Connection, chat_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE contacts SET reach_sent = 0 WHERE chat_id = ?1
         AND identity = (SELECT peer_identity FROM chats WHERE id = ?1)",
        [chat_id],
    )?;
    Ok(())
}

pub fn set_name(
    conn: &Connection,
    identity: &[u8; 32],
    chat_id: &str,
    name: &str,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE contacts SET name = ?3 WHERE identity = ?1 AND chat_id = ?2 AND name IS NOT ?3",
        params![identity.as_slice(), chat_id, name],
    )? != 0)
}

pub fn set_reach(
    conn: &Connection,
    identity: &[u8; 32],
    chat_id: &str,
    token: &str,
    generation: u64,
) -> Result<bool, StoreError> {
    let Ok(generation) = i64::try_from(generation) else {
        return Ok(false);
    };
    Ok(conn.execute(
        "UPDATE contacts SET reach = ?3, reach_generation = ?4
         WHERE identity = ?1 AND chat_id = ?2 AND removed = 0
           AND (reach_generation < ?4 OR (reach_generation = 0 AND ?4 = 0 AND reach IS NOT ?3))",
        params![identity.as_slice(), chat_id, token, generation],
    )? != 0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::store::{chats, schema};

    const BEN: [u8; 32] = [2; 32];

    fn store() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        schema::migrate(&mut conn).unwrap();
        conn
    }

    fn chat(conn: &Connection, id: &str, group: Option<&str>, peer: Option<&[u8]>, at: u64) {
        chats::insert(
            conn,
            &chats::NewChat {
                id,
                mls_group_id: id.as_bytes(),
                group_id: group,
                peer_identity: peer,
                name_from_invite: None,
                kind: if peer.is_some() {
                    crate::outcome::ChatKind::Person
                } else {
                    crate::outcome::ChatKind::Group
                },
            },
            at,
        )
        .unwrap();
    }

    #[test]
    fn orphans_lists_each_one_to_one_once() {
        let conn = store();
        chat(&conn, "older", Some("old"), Some(&BEN), 1);
        chat(&conn, "newer", Some("new"), Some(&BEN), 2);
        chat(&conn, "draft", None, Some(&[3; 32]), 3);
        chat(&conn, "group", Some("group"), None, 4);
        chats::set_name(&conn, "newer", "Ben").unwrap();
        adopt_chats(&conn).unwrap();
        adopt_chats(&conn).unwrap();
        assert_eq!(
            listed(&conn).unwrap(),
            [Contact {
                id: member_id(&BEN),
                name: Some("Ben".into()),
                chat_id: Some("newer".into()),
                reachable: false,
                blocked: false,
                verification: Verification::Unverified,
                handle: None,
                moved_handle: None,
            }]
        );
    }

    #[test]
    fn delayed_reach_cannot_replace_a_newer_generation() {
        let conn = store();
        chat(&conn, "chat", Some("group"), Some(&BEN), 1);
        adopt_chats(&conn).unwrap();
        assert!(set_reach(&conn, &BEN, "chat", "new", 3).unwrap());
        assert!(!set_reach(&conn, &BEN, "chat", "old", 1).unwrap());
        assert!(!set_reach(&conn, &BEN, "chat", "legacy", 0).unwrap());
        assert!(!set_reach(&conn, &BEN, "chat", "duplicate", 3).unwrap());
        assert!(!set_reach(&conn, &BEN, "chat", "out of range", u64::MAX).unwrap());
        assert_eq!(
            row_by_identity(&conn, &BEN)
                .unwrap()
                .unwrap()
                .reach
                .as_deref(),
            Some("new")
        );
    }

    #[test]
    fn a_new_one_to_one_supersedes_a_dead_one() {
        let conn = store();
        chat(&conn, "old", Some("old@cell"), Some(&BEN), 1);
        adopt_chats(&conn).unwrap();
        chats::set_state(&conn, "old", chats::ChatState::Removed).unwrap();
        chat(&conn, "stranded", Some("stranded@cell"), Some(&BEN), 1);
        conn.execute(
            "UPDATE chats SET state = 'stranded' WHERE id = 'stranded'",
            [],
        )
        .unwrap();
        assert!(chats::by_peer(&conn, &BEN).unwrap().is_none());
        chat(&conn, "new", Some("new@cell"), Some(&BEN), 2);
        chats::supersede(&conn, &BEN, "new").unwrap();
        for id in ["old", "stranded"] {
            assert_eq!(
                chats::by_id(&conn, id).unwrap().unwrap().state,
                chats::ChatState::Superseded
            );
        }
        let listed = chats::list(&conn).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "new");
        assert_eq!(chats::by_peer(&conn, &BEN).unwrap().unwrap().id, "new");
        let contact = by_id(&conn, &member_id(&BEN)).unwrap().unwrap();
        assert_eq!(contact.chat_id.as_deref(), Some("new"));
    }

    #[test]
    fn confirmed_rollback_repair_keeps_the_high_water_and_f1_journal() {
        let conn = store();
        chat(&conn, "chat", Some("group"), Some(&BEN), 1);
        adopt_chats(&conn).unwrap();
        let id = member_id(&BEN);
        conn.execute(
            "UPDATE contacts SET mine_selector = 'f1', mine_secret = 'secret' WHERE id = ?1",
            [&id],
        )
        .unwrap();
        observe_grant(&conn, &id, 5, false, false, false).unwrap();
        assert!(has_unbound(&conn).unwrap());
        observe_grant(&conn, &id, 2, false, true, true).unwrap();
        let row = reach_by_id(&conn, &id).unwrap().unwrap();
        assert!(row.removed);
        assert_eq!(row.generation, 5);
        assert_eq!(row.restriction_generation, 2);
        assert_eq!(row.previous.as_deref(), Some("f1"));
        observe_grant(&conn, &id, 5, true, false, false).unwrap();
        let row = reach_by_id(&conn, &id).unwrap().unwrap();
        assert!(row.blocked && !row.removed);
        assert_eq!(row.restriction_generation, 5);
        retire_legacy(&conn, &id, "f1").unwrap();
        assert!(!has_unbound(&conn).unwrap());
    }

    #[test]
    fn signed_removal_wins_at_the_same_version_but_cannot_override_a_newer_grant() {
        let conn = store();
        let id = member_id(&BEN);
        assert!(
            shared::merge(&conn, &BEN, Some("Ben"), Some(("peer-token", 1)), 1, false).unwrap()
        );
        observe_grant(&conn, &id, 2, true, false, false).unwrap();
        assert!(shared::check_grant(&conn, &BEN, 2, shared::GrantHint::Remove, 2).unwrap());
        let checking = reach_by_id(&conn, &id).unwrap().unwrap();
        assert_eq!(checking.removal_hint, Some(2));
        assert!(by_id(&conn, &id).unwrap().unwrap().blocked);

        observe_grant(&conn, &id, 2, false, true, false).unwrap();
        observe_grant(&conn, &id, 2, true, false, false).unwrap();
        observe_grant(&conn, &id, 1, false, false, true).unwrap();
        shared::clear_check(&conn, &id, checking.dirty).unwrap();
        assert!(by_id(&conn, &id).unwrap().is_none());
        let (_, contact, block) = shared::page(&conn, "", 1).unwrap().remove(0);
        assert!(contact.removed && !block.blocked);
        assert_eq!(contact.grant_generation, 2);
        assert!(contact.name.is_none() && contact.reach_for_me.is_none());

        observe_grant(&conn, &id, 3, false, false, false).unwrap();
        assert!(!shared::check_grant(&conn, &BEN, 2, shared::GrantHint::Remove, 3).unwrap());
        assert!(!shared::check_grant(&conn, &BEN, 2, shared::GrantHint::Block, 3).unwrap());
        assert!(!by_id(&conn, &id).unwrap().unwrap().blocked);
    }
}
