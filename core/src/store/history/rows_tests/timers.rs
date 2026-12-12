//! Transferred expiry survives archive promotion (ARCHITECTURE.md D12, §8).

use super::*;

#[test]
fn restore_keeps_original_deadlines_and_remembers_only_unseen_expired_ids() -> Result<(), StoreError>
{
    let conn = store()?;
    conn.execute("UPDATE chats SET timer = 1 WHERE id = 'local'", [])?;
    let live_copy = live(&conn, "local", 1, 1_200, State::Received)?;
    let mut same_id = archived(1, 100);
    same_id.expires_at = Some(1_110);
    let mut timed = archived(2, 80);
    timed.expires_at = Some(1_250);
    let mut expired = archived(3, 70);
    expired.expires_at = Some(1_110);
    restore_chats(
        &conn,
        vec![
            ArchivedChat {
                group_id: GROUP.into(),
                messages: vec![same_id, timed, archived(3, 70), archived(4, 20)],
            },
            ArchivedChat {
                group_id: OTHER_GROUP.into(),
                messages: vec![expired],
            },
        ],
        1_110,
    )?;

    assert!(crate::store::chats::by_group(&conn, OTHER_GROUP)?.is_none());
    assert!(incoming::take_chat(&conn, OTHER_GROUP)?.is_none());
    let (rows, _) = messages::page(&conn, "local", None, 8)?;
    let saved = rows
        .iter()
        .map(|row| (row.message.id.as_str(), row.message.expires_at));
    let expected = [(id(2), Some(1_250)), (id(4), None), (id(1), Some(2_200))];
    assert!(saved.eq(expected.iter().map(|(id, at)| (id.as_str(), *at))));
    assert_eq!(rows[2].rowid, live_copy.rowid);
    let forgotten: (String, i64) = conn.query_row("SELECT id, at FROM forgotten", [], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    assert_eq!(forgotten, (id(3), 1));

    let shipped = export_bounded(&conn, MAX_SEALED_BYTES, 1_250)?.ok_or(StoreError::Db)?;
    let ids: Vec<_> = shipped[0]
        .messages
        .iter()
        .map(|msg| msg.id.as_str())
        .collect();
    assert_eq!(ids, [id(4), id(1)]);
    assert_eq!(shipped[0].messages[1].expires_at, Some(2_200));
    Ok(())
}

#[test]
fn pending_history_expires_before_welcome_without_reappearing_on_replay() -> Result<(), StoreError>
{
    let conn = store()?;
    let mut due = archived(2, 50);
    due.expires_at = Some(75);
    let mut later = archived(3, 25);
    later.expires_at = Some(125);
    restore_chats(
        &conn,
        vec![ArchivedChat {
            group_id: OTHER_GROUP.into(),
            messages: vec![archived(1, 100), due, later],
        }],
        74,
    )?;
    assert_eq!(incoming::next_expiry(&conn)?, Some(75));
    let shipped = export_bounded(&conn, MAX_SEALED_BYTES, 75)?.ok_or(StoreError::Db)?;
    let ids: Vec<_> = shipped[0]
        .messages
        .iter()
        .map(|msg| msg.id.as_str())
        .collect();
    assert_eq!(ids, [id(1), id(3)]);
    assert_eq!(shipped[0].messages[1].expires_at, Some(125));

    incoming::expire_staged(&conn, 75)?;
    assert_eq!(incoming::next_expiry(&conn)?, Some(125));
    assert!(crate::store::chats::by_group(&conn, OTHER_GROUP)?.is_none());
    let mut staged = incoming::take_chat(&conn, OTHER_GROUP)?.ok_or(StoreError::Db)?;
    let ids: Vec<_> = staged.messages.iter().map(|msg| msg.id.as_str()).collect();
    assert_eq!(ids, [id(1), id(3)]);

    // Even an untimed replay or later live arrival cannot restore those words.
    staged.messages.push(archived(2, 50));
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    restore_chats(&conn, vec![staged], 76)?;
    assert!(messages::get(&conn, "other", &id(2))?.is_none());
    let mut live_copy = live(&conn, "local", 4, 200, State::Received)?.message;
    live_copy.id = id(2);
    assert!(messages::insert(&conn, "other", live_copy)?.is_none());
    Ok(())
}

#[test]
fn welcome_checks_staged_expiry_before_the_next_sweep() -> Result<(), StoreError> {
    let conn = store()?;
    let mut expired = archived(1, 25);
    expired.expires_at = Some(50);
    restore_chats(
        &conn,
        vec![ArchivedChat {
            group_id: OTHER_GROUP.into(),
            messages: vec![expired, archived(2, 20)],
        }],
        49,
    )?;
    chat(&conn, "other", Some(OTHER_GROUP), "group", "active")?;
    assert!(crate::history::receive::merge_pending(
        &conn,
        OTHER_GROUP,
        "other"
    )?);
    assert!(messages::get(&conn, "other", &id(1))?.is_none());
    let kept = messages::get(&conn, "other", &id(2))?.ok_or(StoreError::Db)?;
    assert_eq!(kept.message.text, "history 2");
    Ok(())
}
