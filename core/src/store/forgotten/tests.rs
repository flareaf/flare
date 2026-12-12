//! Device-local erasure across live delivery and history replay
//! (ARCHITECTURE.md D5, D12; docs/guidelines/envelopes.md E2).

use super::*;
use crate::history::archive::ArchivedChat;
use crate::store::{
    chats,
    history::rows::{
        export_chats, merge_chat,
        tests::{GROUP, OTHER_GROUP, archived, chat, id, live, store},
    },
    messages::{self, State, System},
    outbox, reactions,
};

#[test]
fn local_erasure_cancels_the_selected_send_and_preserves_other_rows() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    live(&conn, "other", 1, 1, State::Sending)?;
    live(&conn, "other", 2, 1, State::Sending)?;
    let notice = messages::system_line(&conn, "local", System::Rejoined, 1)?;
    live(&conn, "local", 4, 1, State::Received)?;
    let target = live(&conn, "local", 1, 2, State::Sending)?;
    assert!(crate::store::reads::advance(&conn, "local")?.is_some());
    outbox::queue_message(&conn, "local", Some(&id(1)), b"cancel", 2)?;
    outbox::queue_message(&conn, "other", Some(&id(1)), b"keep", 2)?;
    let member = [1; 32];
    reactions::set(&conn, "local", &id(1), &member, Some("👍"), 2, "add")?;
    reactions::set(&conn, "local", &id(1), &[2; 32], None, 2, "remove")?;
    reactions::set(&conn, "other", &id(1), &member, Some("❤️"), 2, "keep")?;

    let ids = [id(1), notice.message.id.clone(), id(2), id(1), id(3)];
    assert_eq!(forget(&conn, "local", &ids, 3)?, [id(1)]);
    assert!(messages::get(&conn, "local", &id(1))?.is_none());
    assert!(messages::get(&conn, "local", &notice.message.id)?.is_some());
    assert!(messages::get(&conn, "other", &id(1))?.is_some());
    let queued: (String, u32) =
        conn.query_row("SELECT min(chat_id), count(*) FROM outbox", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    assert_eq!(queued, ("other".into(), 1));
    assert_eq!(reactions::last_at(&conn, "local", &id(1), &member)?, None);
    assert_eq!(reactions::last_at(&conn, "local", &id(1), &[2; 32])?, None);
    assert_eq!(
        reactions::last_at(&conn, "other", &id(1), &member)?,
        Some(2)
    );
    assert!(!reactions::set(
        &conn,
        "local",
        &id(1),
        &member,
        Some("👍"),
        4,
        "late"
    )?);

    assert!(messages::insert(&conn, "local", target.message)?.is_none());
    let next = live(&conn, "local", 2, 2, State::Received)?;
    assert!(next.rowid > target.rowid);
    assert_eq!(
        chats::by_id(&conn, "local")?.ok_or(StoreError::Db)?.unread,
        1
    );
    live(&conn, "local", 3, 2, State::Received)?;
    Ok(())
}

#[test]
fn own_erasure_blocks_messages_and_archives_that_arrive_later() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    live(&conn, "other", 3, 1, State::Sending)?;
    live(&conn, "other", 1, 1, State::Sending)?;
    live(&conn, "local", 1, 1, State::Sending)?;
    outbox::queue_message(&conn, "other", Some(&id(3)), b"cancel", 1)?;
    let batch = [id(2), id(3), id(1), id(3)];
    assert_eq!(
        forget_anywhere(&conn, &batch, 2)?,
        [
            ("local".into(), vec![id(1)]),
            ("other".into(), vec![id(3), id(1)])
        ],
    );
    assert!(forget_anywhere(&conn, &batch, 3)?.is_empty());
    let queued: u32 = conn.query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))?;
    assert_eq!(queued, 0);

    let unaffected = live(&conn, "other", 4, 2, State::Received)?;
    for n in 1..=3 {
        let mut replay = unaffected.message.clone();
        replay.id = id(n);
        assert!(messages::insert(&conn, "local", replay)?.is_none());
    }
    let archive = ArchivedChat {
        group_id: GROUP.into(),
        messages: (1..=4).map(|n| archived(n, 1)).collect(),
    };
    merge_chat(&conn, "local", &archive)?;
    let (rows, _) = messages::page(&conn, "local", None, 8)?;
    let ids: Vec<_> = rows.iter().map(|row| row.message.id.as_str()).collect();
    assert_eq!(ids, [id(4)]);
    Ok(())
}

#[test]
fn forgotten_ids_are_scrubbed_from_staged_history_in_either_order() -> Result<(), StoreError> {
    for delete_first in [false, true] {
        let conn = store()?;
        let mut reply = archived(3, 3);
        reply.reply_to = Some(id(2));
        let mut forward = archived(1, 1);
        forward.forwarded = true;
        let archive = ArchivedChat {
            group_id: OTHER_GROUP.into(),
            messages: vec![reply, archived(2, 2), forward],
        };
        if delete_first {
            forget_anywhere(&conn, &[id(2)], 2)?;
        }
        incoming::stage_chat(&conn, &archive)?;
        if !delete_first {
            forget_anywhere(&conn, &[id(2)], 2)?;
        }
        let kept = vec![archive.messages[0].clone(), archive.messages[2].clone()];
        let exported = export_chats(&conn)?.ok_or(StoreError::Db)?;
        assert_eq!(exported[0].group_id, OTHER_GROUP);
        assert!(exported[0].messages == kept);
        // Inspect the durable packet, not just the separately filtered exporter.
        let staged = incoming::take_chat(&conn, OTHER_GROUP)?.ok_or(StoreError::Db)?;
        assert!(staged.messages == kept);
        chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
        merge_chat(&conn, "other", &staged)?;
        assert!(messages::get(&conn, "other", &id(2))?.is_none());
    }
    Ok(())
}
