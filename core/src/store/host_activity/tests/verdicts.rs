//! Durable verdict order across deletes and rooms (ARCHITECTURE.md §6).

use super::*;

#[test]
fn verdict_migration_preserves_deleted_answer_cursors_and_exact_rooms() -> Result<(), StoreError> {
    let conn = store()?;
    conn.execute_batch("DROP VIEW host_activity_order; DROP TABLE host_verdicts;")?;
    let ask = text(&conn, "a", "ask", true)?;
    asks::insert(&conn, "a", &ask.message, &HOST, true, &["Yes".into()])?;
    conn.execute(
        "INSERT INTO host_answers (seq, chat_id, ask_id, sender, from_agent, option, sent_at, event_id)
         VALUES (7, 'a', 'ask', ?1, 0, 0, 20, 'legacy')",
        [HUMAN.as_slice()],
    )?;
    conn.execute("DELETE FROM host_answers", [])?;
    conn.execute_batch(VERDICTS_MIGRATION)?;
    assert_eq!(watermarks(&conn)?.1, 7);

    let deliver = |chat_id, send_id, sent, event_id| {
        verdict(
            &conn,
            Verdict {
                chat_id,
                send_id,
                sent,
                event_id,
                sender: &HUMAN,
                at: 21,
            },
        )
    };
    assert!(deliver("a", "hold", true, "approved")?);
    assert!(!deliver("a", "hold", false, "duplicate")?);
    let first = verdicts(&conn, "a", 7)?;
    assert_eq!(
        (first[0].id.as_str(), first[0].sender, first[0].sent),
        ("approved", HUMAN, true)
    );
    assert!(verdicts(&conn, "b", 7)?.is_empty());
    let before_answer = watermarks(&conn)?.1;
    let vote = asks::Answer {
        option: 0,
        sent_at: 22,
        event_id: "vote".into(),
    };
    assert!(asks::answer(&conn, "a", "ask", &HUMAN, false, &vote)?);
    assert!(answer(
        &conn,
        Answer {
            chat_id: "a",
            ask_id: "ask",
            event_id: &vote.event_id,
            sender: &HUMAN,
            from_agent: false,
            me: &HOST,
            option: 0,
            at: 22,
        },
    )?);
    let recorded = answers(&conn, "a", &HOST, 0, before_answer)?;
    assert!(recorded[0].seq > first[0].seq);
    let after_answer = watermarks(&conn)?.1;
    chats::delete(&conn, "a")?;
    assert_eq!(watermarks(&conn)?.1, after_answer);
    assert!(deliver("b", "hold", false, "declined")?);
    let next = verdicts(&conn, "b", after_answer)?;
    assert_eq!((next[0].send_id.as_str(), next[0].sent), ("hold", false));
    Ok(())
}
