//! Who is in each group, as this device last merged it: one row per member
//! key, its untrusted name, and whether it is an admin (ARCHITECTURE.md §1,
//! §7; docs/guidelines/envelopes.md E2; docs/guidelines/text.md T1, T3).

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params};

use super::StoreError;
use crate::contacts::member_id;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    Person,
    Agent,
}

impl MemberKind {
    fn text(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub identity: [u8; 32],
    pub name: Option<String>,
    pub kind: MemberKind,
    pub admin: bool,
}

pub type Names = HashMap<[u8; 32], Option<String>>;

pub fn list(conn: &Connection, chat_id: &str) -> Result<Vec<Member>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT identity, name, kind, admin FROM members
         WHERE chat_id = ?1 AND left_at IS NULL ORDER BY identity",
    )?;
    let rows = statement.query_map([chat_id], |row| {
        let kind: String = row.get(2)?;
        Ok(Member {
            identity: row.get(0)?,
            name: row.get(1)?,
            kind: if kind == "agent" {
                MemberKind::Agent
            } else {
                MemberKind::Person
            },
            admin: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Marks absent members as left, keeping their rows for historical messages.
/// A profile learned in the group wins over a contact name used to fill gaps.
/// The caller holds the same transaction that stores the new MLS epoch.
pub fn replace_all(
    conn: &Connection,
    chat_id: &str,
    previous: &[Member],
    members: &[Member],
    now: u64,
) -> Result<(), StoreError> {
    let mut put = conn.prepare_cached(
        "INSERT INTO members (chat_id, identity, name, kind, admin) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(chat_id, identity) DO UPDATE SET name = coalesce(members.name, excluded.name),
           kind = excluded.kind, admin = excluded.admin, left_at = NULL
         WHERE members.left_at IS NOT NULL OR members.admin != excluded.admin
            OR members.kind != excluded.kind OR (members.name IS NULL AND excluded.name IS NOT NULL)",
    )?;
    let current: HashSet<_> = members.iter().map(|member| member.identity).collect();
    let mut leave = conn.prepare_cached(
        "UPDATE members SET left_at = ?3 WHERE chat_id = ?1 AND identity = ?2 AND left_at IS NULL",
    )?;
    for prior in previous {
        if !current.contains(&prior.identity) {
            leave.execute(params![chat_id, prior.identity, now as i64])?;
        }
    }
    for member in members {
        put.execute(params![
            chat_id,
            member.identity,
            member.name,
            member.kind.text(),
            member.admin,
        ])?;
    }
    Ok(())
}

pub fn names(conn: &Connection, chat_id: &str) -> Result<Names, StoreError> {
    let mut statement =
        conn.prepare_cached("SELECT identity, name FROM members WHERE chat_id = ?1")?;
    let rows = statement.query_map([chat_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn name(
    conn: &Connection,
    chat_id: &str,
    key: &[u8; 32],
) -> Result<Option<String>, StoreError> {
    use rusqlite::OptionalExtension as _;
    Ok(conn
        .prepare_cached("SELECT name FROM members WHERE chat_id = ?1 AND identity = ?2")?
        .query_row(params![chat_id, key], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// Names a member no contact or profile has named yet: an engagement
/// room's sponsor as the link called them (agents.md A8). The name stays
/// untrusted text, and the sponsor's own profile replaces it.
pub(crate) fn name_if_unnamed(
    conn: &Connection,
    chat_id: &str,
    identity: &[u8; 32],
    name: &str,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "UPDATE members SET name = ?3 WHERE chat_id = ?1 AND identity = ?2 AND name IS NULL",
    )?
    .execute(params![chat_id, identity, name])?;
    Ok(())
}

pub(crate) fn has_agent_history(conn: &Connection, chat_id: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM members WHERE chat_id = ?1 AND kind = 'agent')",
        )?
        .query_row([chat_id], |row| row.get(0))?)
}

/// Resolves active members in one pass; a departed member cannot be targeted.
pub fn matching<'a>(
    members: &'a [Member],
    ids: &HashSet<&str>,
) -> impl Iterator<Item = &'a Member> {
    members
        .iter()
        .filter(move |member| ids.contains(member_id(&member.identity).as_str()))
}

/// Streams the currently present identities without allocating names.
pub(crate) fn visit_active_identities(
    conn: &Connection,
    chat_id: &str,
    mut visit: impl FnMut(&[u8; 32]) -> bool,
) -> Result<(), StoreError> {
    let mut query =
        conn.prepare_cached("SELECT identity FROM members WHERE chat_id = ?1 AND left_at IS NULL")?;
    let mut rows = query.query([chat_id])?;
    while let Some(row) = rows.next()? {
        let identity = row.get_ref(0)?.as_blob().map_err(|_| StoreError::Db)?;
        let identity = identity.try_into().map_err(|_| StoreError::Db)?;
        if !visit(identity) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn members_who_left_keep_their_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = super::super::Store::open(&dir.path().join("flare.db"), &[42; 32]).unwrap();
        let member = Member {
            identity: [7; 32],
            name: Some("Ben".to_owned()),
            kind: MemberKind::Person,
            admin: false,
        };
        store
            .tx(|tx| {
                use super::super::chats::{self, NewChat};
                use crate::outcome::ChatKind;
                chats::insert(
                    tx,
                    &NewChat {
                        id: "group",
                        group_id: Some("delivery@cell"),
                        mls_group_id: b"mls",
                        kind: ChatKind::Group,
                        peer_identity: None,
                        name_from_invite: None,
                    },
                    1,
                )?;
                replace_all(tx, "group", &[], std::slice::from_ref(&member), 1)?;
                assert!(crate::store::profiles::member(
                    tx,
                    "group",
                    &member.identity,
                    "  Profile\tName ",
                    Default::default()
                )?);
                replace_all(tx, "group", std::slice::from_ref(&member), &[], 2)?;
                Ok(())
            })
            .unwrap();
        assert!(list(store.conn(), "group").unwrap().is_empty());
        assert_eq!(
            names(store.conn(), "group")
                .unwrap()
                .get(&member.identity)
                .unwrap()
                .as_deref(),
            Some("Profile Name")
        );
    }
}
