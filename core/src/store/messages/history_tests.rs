//! History merge and live timeline replay proofs (docs/guidelines/delivery.md D2;
//! docs/guidelines/envelopes.md E2).

use super::*;
use crate::history::archive::ArchivedChat;
use crate::store::history::rows::{
    export_chats, merge_chat,
    tests::{AUTHOR, GROUP, OTHER_GROUP, archived, chat, id, live, store},
};
use crate::store::{chats, messages};

#[test]
fn older_rows_keep_live_cursors_and_unread_boundary() -> Result<(), StoreError> {
    let mut conn = store()?;
    let read = live(&conn, "local", 1, 300, State::Received)?;
    assert!(crate::store::reads::advance(&conn, "local")?.is_some());
    let unread = live(&conn, "local", 2, 1, State::Received)?;
    let issued = Cursor::of(&unread).text();
    let archive = ArchivedChat {
        group_id: GROUP.into(),
        messages: vec![archived(3, 200), archived(4, 100)],
    };
    let tx = conn.transaction()?;
    merge_chat(&tx, "local", &archive)?;
    tx.commit()?;

    let before = Cursor::parse(&issued).ok_or(StoreError::Db)?;
    let (page, more) = messages::page(&conn, "local", Some(before), 8)?;
    let ids: Vec<_> = page.iter().map(|row| row.message.id.as_str()).collect();
    assert_eq!(ids, [id(3), id(4), id(1)]);
    assert!(!more);
    assert_eq!((page[0].message.at, page[1].message.at), (200, 100));
    assert_eq!(
        (page[0].message.sender, page[2].rowid),
        (Some(AUTHOR), read.rowid)
    );
    let (latest, _) = messages::page(&conn, "local", None, 1)?;
    assert_eq!(Cursor::of(&latest[0]).text(), issued);
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        1
    );
    assert!(crate::store::reads::advance(&conn, "local")?.is_some());
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        0
    );
    Ok(())
}

#[test]
fn archive_replay_keeps_first_copy_and_ids_are_global() -> Result<(), StoreError> {
    let mut conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    let live = live(&conn, "local", 1, 300, State::Sent)?;
    let mut archive = ArchivedChat {
        group_id: GROUP.into(),
        messages: vec![archived(1, 1), archived(2, 2)],
    };
    let tx = conn.transaction()?;
    merge_chat(&tx, "local", &archive)?;
    let first = messages::get(&tx, "local", &id(2))?.ok_or(StoreError::Db)?;
    archive.messages[1].text = "different copy".into();
    merge_chat(&tx, "local", &archive)?;
    archive.group_id = OTHER_GROUP.into();
    merge_chat(&tx, "other", &archive)?;
    tx.commit()?;

    let (local, _) = messages::page(&conn, "local", None, 8)?;
    let (other, _) = messages::page(&conn, "other", None, 8)?;
    assert_eq!(local.len(), 2);
    assert_eq!(
        (local[0].rowid, local[0].message.text.as_str()),
        (first.rowid, "history 2")
    );
    assert_eq!(
        (local[1].rowid, local[1].message.text.as_str()),
        (live.rowid, "live 1")
    );
    assert_eq!(other.len(), 2);
    assert!(other[0].rowid < other[1].rowid && other[1].rowid < first.rowid && first.rowid < 0);
    assert_eq!(
        chats::by_id(&conn, "other")?.ok_or(StoreError::Db)?.unread,
        0
    );
    Ok(())
}

#[test]
fn first_live_copy_promotes_only_its_archive_row_and_replay_is_read() -> Result<(), StoreError> {
    let conn = store()?;
    let prior = live(&conn, "local", 1, 300, State::Received)?;
    assert!(crate::store::reads::advance(&conn, "local")?.is_some());
    let mut archived_reply = archived(3, 200);
    archived_reply.reply_to = Some(id(2));
    archived_reply.expires_at = Some(i64::MAX as u64);
    merge_chat(
        &conn,
        "local",
        &ArchivedChat {
            group_id: GROUP.into(),
            messages: vec![archived(2, 100), archived_reply],
        },
    )?;
    let unchanged = get(&conn, "local", &id(2))?.ok_or(StoreError::Db)?;
    let original = get(&conn, "local", &id(3))?.ok_or(StoreError::Db)?;
    assert_eq!(original.message.reply_to, Some(id(2)));
    assert!(!original.message.forwarded);
    let archive = export_chats(&conn)?.ok_or(StoreError::Db)?;
    assert_eq!(archive[0].messages[1].reply_to, Some(id(2)));
    let archive_cut = Cursor::of(&original);
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        0
    );

    let mut arrival = original.message;
    arrival.text = "live 3".into();
    arrival.at = 1;
    arrival.reply_to = None;
    arrival.forwarded = true;
    arrival.expires_at = None;
    let promoted = insert(&conn, "local", arrival)?.ok_or(StoreError::Db)?;
    assert!(original.rowid < 0 && promoted.rowid > prior.rowid);
    assert_eq!(promoted.message.text, "live 3");
    assert_eq!(promoted.message.expires_at, Some(i64::MAX as u64));
    let (latest, _) = page(&conn, "local", None, 1)?;
    assert_eq!(latest[0].message.reply_to, None);
    assert!(latest[0].message.forwarded);
    let archive = export_chats(&conn)?.ok_or(StoreError::Db)?;
    assert_eq!(archive[0].messages[2].reply_to, None);
    assert!(archive[0].messages[2].forwarded);
    let (page, _) = page(&conn, "local", Some(archive_cut), 8)?;
    assert_eq!(
        page.iter().map(|row| row.rowid).collect::<Vec<_>>(),
        [unchanged.rowid]
    );
    assert_eq!(
        get(&conn, "local", &id(1))?.ok_or(StoreError::Db)?.rowid,
        prior.rowid
    );
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        1
    );

    assert!(crate::store::reads::advance(&conn, "local")?.is_some());
    assert!(insert(&conn, "local", promoted.message)?.is_none());
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        0
    );
    Ok(())
}
