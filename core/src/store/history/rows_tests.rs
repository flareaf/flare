//! Timeline history forwarding and ordering (ARCHITECTURE.md D12;
//! docs/guidelines/envelopes.md E2).

#[path = "rows_tests/timers.rs"]
mod timers;

use super::*;
use crate::store::history::incoming;
use crate::store::messages::{Message, State};
use crate::store::{edits, messages, schema};

pub(crate) const GROUP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaa@localhost:4181";
pub(crate) const OTHER_GROUP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaae@localhost:4181";
pub(crate) const AUTHOR: [u8; 32] = [9; 32];

pub(crate) fn chat(
    conn: &Connection,
    id: &str,
    delivery: Option<&str>,
    kind: &str,
    state: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO chats (id, group_id, mls_group_id, kind, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)",
        params![id, delivery, id.as_bytes(), kind, state],
    )?;
    Ok(())
}

pub(crate) fn store() -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    schema::migrate(&mut conn)?;
    chat(&conn, "local", Some(GROUP), "person", "active")?;
    Ok(conn)
}

pub(crate) fn id(n: u8) -> String {
    b64url(&[n; 16])
}

pub(crate) fn live(
    conn: &Connection,
    chat: &str,
    n: u8,
    at: u64,
    state: State,
) -> Result<messages::Stored, StoreError> {
    let mine = state != State::Received;
    messages::insert(
        conn,
        chat,
        Message {
            id: id(n),
            mine,
            text: format!("live {n}"),
            at,
            expires_at: None,
            state,
            system: None,
            sender: (!mine).then_some(AUTHOR),
            reply_to: None,
            forwarded: false,
            mentions_me: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
        },
    )?
    .ok_or(StoreError::Db)
}

pub(crate) fn archived(n: u8, at: u64) -> ArchivedMessage {
    ArchivedMessage {
        id: id(n),
        mine: false,
        text: format!("history {n}"),
        at,
        expires_at: None,
        sender: Some(b64url(&AUTHOR)),
        reply_to: None,
        forwarded: false,
        mentions_me: false,
        edited_at: None,
        edit_event: None,
        retracted: false,
    }
}

#[test]
fn export_omits_unshareable_rows_and_chats() -> Result<(), StoreError> {
    let conn = store()?;
    for (chat_id, delivery, kind, state) in [
        ("own", Some(OTHER_GROUP), "own", "active"),
        (
            "superseded",
            Some("aaaaaaaaaaaaaaaaaaaaaaaaai@localhost"),
            "person",
            "superseded",
        ),
        (
            "agent",
            Some("aaaaaaaaaaaaaaaaaaaaaaaaam@localhost"),
            "agent",
            "active",
        ),
        ("unbound", None, "person", "active"),
    ] {
        chat(&conn, chat_id, delivery, kind, state)?;
        live(&conn, chat_id, 1, 50, State::Received)?;
    }
    live(&conn, "local", 2, 200, State::Received)?;
    live(&conn, "local", 3, 100, State::Sent)?;
    live(&conn, "local", 4, 300, State::Sending)?;
    live(&conn, "local", 5, 300, State::Failed)?;
    messages::system_line(&conn, "local", messages::System::Rejoined, 300)?;

    let chats = export_chats(&conn)?.ok_or(StoreError::Db)?;
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].group_id, GROUP);
    let ids: Vec<_> = chats[0]
        .messages
        .iter()
        .map(|row| row.id.as_str())
        .collect();
    assert_eq!(ids, [id(2), id(3)]);
    assert_eq!(
        chats[0].messages[0].sender.as_deref(),
        Some(b64url(&AUTHOR).as_str())
    );
    assert!(chats[0].messages[1].mine);
    Ok(())
}

#[test]
fn export_forwards_staged_chats_and_keeps_bound_timeline_rows() -> Result<(), StoreError> {
    let conn = store()?;
    let own = "aaaaaaaaaaaaaaaaaaaaaaaaai@localhost";
    chat(&conn, "own", Some(own), "own", "active")?;
    conn.execute("UPDATE chats SET state = 'leaving' WHERE id = 'local'", [])?;
    assert_eq!(import_chat_id(&conn, GROUP)?.as_deref(), Some("local"));
    live(&conn, "local", 1, 50, State::Received)?;
    let mut mention = archived(2, 2);
    mention.mentions_me = true;
    for (group_id, messages) in [
        (GROUP, vec![archived(1, 1), mention, archived(2, 3)]),
        (OTHER_GROUP, vec![archived(3, 4)]),
        (own, vec![archived(4, 5)]),
    ] {
        incoming::stage_chat(
            &conn,
            &ArchivedChat {
                group_id: group_id.into(),
                messages,
            },
        )?;
    }

    let chats = export_chats(&conn)?.ok_or(StoreError::Db)?;
    assert_eq!(chats.len(), 2);
    assert_eq!(chats[0].group_id, GROUP);
    let texts: Vec<_> = chats[0]
        .messages
        .iter()
        .map(|row| row.text.as_str())
        .collect();
    assert_eq!(texts, ["history 2", "live 1"]);
    assert!(chats[0].messages[0].mentions_me);
    assert_eq!(chats[1].group_id, OTHER_GROUP);
    assert_eq!(chats[1].messages[0].id, id(3));
    assert!(crate::store::chats::by_group(&conn, OTHER_GROUP)?.is_none());
    let archive = Archive {
        v: VERSION,
        chats,
        contacts: Vec::new(),
        blocks: Vec::new(),
        settings: Default::default(),
    };
    let exact = sealed_len(archive.encode().map_err(|_| StoreError::Db)?.len() as u64);
    assert!(export_bounded(&conn, exact, 0)?.is_some());
    assert!(export_bounded(&conn, exact - 1, 0)?.is_none());
    Ok(())
}

#[test]
fn mentions_survive_portable_history_until_the_live_delivery() -> Result<(), StoreError> {
    let source = store()?;
    let mut message = live(&source, "local", 1, 1, State::Received)?.message;
    message.id = id(2);
    message.mentions_me = true;
    messages::insert(&source, "local", message)?.ok_or(StoreError::Db)?;

    let follower = store()?;
    restore_chats(&follower, export_chats(&source)?.ok_or(StoreError::Db)?, 0)?;
    let (page, _) = messages::page(&follower, "local", None, 10)?;
    assert_eq!(
        page.iter()
            .map(|row| row.message.mentions_me)
            .collect::<Vec<_>>(),
        [false, true]
    );
    let delivered = live(&follower, "local", 2, 2, State::Received)?;
    assert!(!delivered.message.mentions_me);
    assert!(
        !messages::get(&follower, "local", &id(2))?
            .ok_or(StoreError::Db)?
            .message
            .mentions_me
    );
    Ok(())
}

/// Portable history carries readable source cleaned as older readers check
/// it and never the marker (E6); only the live delivery brings both.
#[test]
fn portable_history_is_plain_source_until_the_live_copy() -> Result<(), StoreError> {
    let source = store()?;
    let text = "  # Plan \u{1F468}\u{200D}\u{1F469}\n  - [site](https://example.org)";
    let plain = "# Plan \u{1F468}\u{1F469}\n  - [site](https://example.org)";
    let mut message = live(&source, "local", 1, 1, State::Received)?.message;
    message.id = id(2);
    message.text = text.into();
    messages::insert_text(&source, "local", message.clone(), Some(1))?.ok_or(StoreError::Db)?;
    let chats = export_chats(&source)?.ok_or(StoreError::Db)?;
    let archived = chats[0].messages.iter().find(|row| row.id == id(2));
    assert_eq!(archived.map(|row| row.text.as_str()), Some(plain));

    let follower = store()?;
    restore_chats(&follower, chats, 0)?;
    let restored = messages::get(&follower, "local", &id(2))?.ok_or(StoreError::Db)?;
    assert_eq!(
        (restored.message.text.as_str(), restored.text_format),
        (plain, None)
    );
    let delivered =
        messages::insert_text(&follower, "local", message, Some(1))?.ok_or(StoreError::Db)?;
    assert_eq!(
        (delivered.message.text.as_str(), delivered.text_format),
        (text, Some(1))
    );
    Ok(())
}

#[test]
fn archived_edits_and_tombstones_survive_live_promotion_and_old_history() -> Result<(), StoreError>
{
    let source = store()?;
    let edited = live(&source, "local", 1, 1, State::Received)?.message.id;
    let removed = live(&source, "local", 2, 1, State::Received)?.message.id;
    assert!(edits::apply(
        &source,
        "local",
        &edited,
        "new words",
        None,
        3,
        &id(7)
    )?);
    assert!(edits::apply(
        &source,
        "local",
        &removed,
        "erased words",
        None,
        4,
        &id(8)
    )?);
    assert!(edits::retract(&source, "local", &removed)?);
    let archive = Archive {
        v: VERSION,
        chats: export_chats(&source)?.ok_or(StoreError::Db)?,
        contacts: Vec::new(),
        blocks: Vec::new(),
        settings: Default::default(),
    };
    let wire = archive.encode().map_err(|_| StoreError::Db)?;
    let archive = Archive::decode(&wire).map_err(|_| StoreError::Db)?;

    let follower = store()?;
    merge_chat(&follower, "local", &archive.chats[0])?;
    let promoted = live(&follower, "local", 1, 1, State::Received)?;
    let tombstone = live(&follower, "local", 2, 1, State::Received)?;
    assert!(promoted.rowid > 0 && tombstone.rowid > promoted.rowid);
    assert_eq!(promoted.message.text, "new words");
    assert_eq!(promoted.message.edited_at, Some(3));
    assert_eq!(promoted.message.edit_event, Some(id(7)));
    assert!(tombstone.message.retracted && tombstone.message.text.is_empty());
    assert!(tombstone.message.edited_at.is_none() && tombstone.message.edit_event.is_none());

    let mut older = archived(1, 1);
    older.edited_at = Some(2);
    older.edit_event = Some(id(9));
    merge_chat(
        &follower,
        "local",
        &ArchivedChat {
            group_id: GROUP.into(),
            messages: vec![older, archived(2, 1)],
        },
    )?;
    assert_eq!(
        messages::get(&follower, "local", &edited)?
            .ok_or(StoreError::Db)?
            .message
            .text,
        "new words"
    );
    let removed = messages::get(&follower, "local", &removed)?.ok_or(StoreError::Db)?;
    assert!(removed.message.retracted && removed.message.text.is_empty());
    Ok(())
}

#[test]
fn archive_retraction_erases_a_matching_live_row_and_staged_duplicates() -> Result<(), StoreError> {
    for stage_first in [true, false] {
        let conn = store()?;
        let live = live(&conn, "local", 1, 1, State::Received)?;
        let staged = ArchivedChat {
            group_id: GROUP.into(),
            messages: vec![archived(1, 1), archived(2, 1)],
        };
        if stage_first {
            incoming::stage_chat(&conn, &staged)?;
        }
        let mut tombstone = archived(1, 1);
        tombstone.text.clear();
        tombstone.retracted = true;
        tombstone.sender = Some(b64url(&[2; 32]));
        let mut archive = ArchivedChat {
            group_id: GROUP.into(),
            messages: vec![tombstone],
        };
        merge_chat(&conn, "local", &archive)?;
        let existing = messages::get(&conn, "local", &live.message.id)?.ok_or(StoreError::Db)?;
        assert!(!existing.message.retracted);

        archive.messages[0].sender = Some(b64url(&AUTHOR));
        merge_chat(&conn, "local", &archive)?;
        if !stage_first {
            incoming::stage_chat(&conn, &staged)?;
        }
        let pending = incoming::take_chat(&conn, GROUP)?.ok_or(StoreError::Db)?;
        assert_eq!(pending.messages.len(), 1);
        assert_eq!(pending.messages[0].id, id(2));
        let erased = messages::get(&conn, "local", &live.message.id)?.ok_or(StoreError::Db)?;
        assert_eq!(erased.rowid, live.rowid);
        assert!(erased.message.retracted && erased.message.text.is_empty());
    }
    Ok(())
}
