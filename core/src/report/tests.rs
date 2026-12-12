//! Abuse draft privacy and RFC 6068 boundaries (decision 37; F2–F4, E3).

use super::*;
use crate::store::history::rows::tests::{AUTHOR, OTHER_GROUP, chat, store};
use percent_encoding::percent_decode_str;
use rusqlite::params;

const OTHER: [u8; 32] = [8; 32];

#[test]
fn rejects_nonmail_or_ambiguous_targets() {
    for target in [
        "",
        "127.0.0.1",
        "[::1]",
        "localhost",
        "localhost:4181",
        "cell.local",
        "server.internal",
        "cell.example.test",
        "https://cell.example.com",
        "cell.example.com:443",
        "cell.example.com.",
        "cell..com",
        "cell-.com",
        "cell.example.com?bcc=foo",
        "cell.example.com#fragment",
        "evil@cell.example.com",
        "cell%2Eexample.com",
        "café.example.com",
        "a.b\r\n",
        "a.123",
    ] {
        assert_eq!(abuse_address(target), None, "{target:?}");
    }
    assert_eq!(
        abuse_address("cell-2.example.com").as_deref(),
        Some("abuse@cell-2.example.com")
    );
}

fn row(
    conn: &Connection,
    chat: &str,
    id: &str,
    at: i64,
    author: &[u8; 32],
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, sender, state)
         VALUES (?1, ?2, 0, ?2, ?3, ?4, 'received')",
        params![chat, id, at, author],
    )?;
    Ok(())
}

#[test]
fn selected_evidence_is_recent_exact_and_peer_authored() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "person", "active")?;
    conn.execute("UPDATE chats SET peer_identity = ?1", [&AUTHOR])?;
    contacts::remember(&conn, &AUTHOR, "local")?;
    let id = crate::contacts::member_id(&AUTHOR);
    let contact = contacts::row_by_id(&conn, &id)?.ok_or(StoreError::Db)?;
    row(&conn, "other", "elsewhere only", 10, &AUTHOR)?;
    row(&conn, "other", "first", 8, &AUTHOR)?;
    row(&conn, "local", "too old", 11, &AUTHOR)?;
    for n in 0..50 {
        row(&conn, "local", &format!("filler {n}"), 0, &AUTHOR)?;
    }
    row(&conn, "local", "first", 2_000, &AUTHOR)?;
    row(&conn, "local", "second", 1_000, &AUTHOR)?;
    row(&conn, "local", "mine", 10, &AUTHOR)?;
    row(&conn, "local", "agent", 10, &OTHER)?;
    row(&conn, "local", "expired", 10, &AUTHOR)?;
    row(&conn, "local", "forward", 10, &AUTHOR)?;
    row(&conn, "local", "retracted", 10, &AUTHOR)?;
    row(&conn, "local", "ask", 10, &AUTHOR)?;
    conn.execute_batch(
        "UPDATE messages SET mine = 1 WHERE id = 'mine';
         UPDATE messages SET expires_at = 8 WHERE id = 'expired';
         UPDATE messages SET forwarded = 1 WHERE id = 'forward';
         UPDATE messages SET retracted = 1 WHERE id = 'retracted';
         INSERT INTO asks (chat_id, message_id, asker, from_agent, options, at)
         SELECT chat_id, id, sender, 0, '[\"a\",\"b\"]', at FROM messages WHERE id = 'ask';",
    )?;
    let ids = [
        "second",
        "first",
        "too old",
        "elsewhere only",
        "mine",
        "agent",
        "expired",
        "forward",
        "retracted",
        "ask",
    ]
    .map(String::from);
    let evidence = selected(&conn, &contact, &ids, 8)?;
    assert_eq!(
        evidence
            .iter()
            .map(|row| row.message.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    conn.execute(
        "UPDATE chats SET peer_identity = ?1 WHERE id = 'local'",
        [&OTHER],
    )?;
    assert!(selected(&conn, &contact, &ids, 8)?.is_empty());
    Ok(())
}

#[test]
fn encodes_reserved_unicode_and_key_without_handle() -> Result<(), StoreError> {
    let conn = store()?;
    row(&conn, "local", "one", 1_234, &AUTHOR)?;
    conn.execute(
        "UPDATE messages SET text = ?1",
        ["é &bcc=elsewhere@example.com?#%\r\nend"],
    )?;
    let evidence = messages::page(&conn, "local", None, 1)?.0;
    let draft = draft("abuse@example.com".into(), None, &AUTHOR, &evidence);
    let prefix = "mailto:abuse@example.com?subject=Report%3A%20a%20Flare%20account&body=";
    let body = draft.url().strip_prefix(prefix).ok_or(StoreError::Db)?;
    assert!(!body.contains(['&', '?', '#', '=', '\r', '\n']));
    let decoded = percent_decode_str(body).decode_utf8_lossy();
    assert!(decoded.starts_with(&format!("Account key: {}\r\n", b64url(&AUTHOR))));
    assert!(decoded.ends_with("[1970-01-01T00:00:01Z] é &bcc=elsewhere@example.com?#%  end"));
    Ok(())
}

#[test]
fn keeps_whole_lines_under_url_cap_and_trims_by_character() -> Result<(), StoreError> {
    let conn = store()?;
    for (id, at) in [("invalid time", -1), ("one", 1_000), ("two", 2_000)] {
        row(&conn, "local", id, at, &AUTHOR)?;
    }
    let text = format!("{}secret past limit", "🔥".repeat(500));
    conn.execute(
        "UPDATE messages SET text = ?1 WHERE id != 'invalid time'",
        [text],
    )?;
    let evidence = messages::page(&conn, "local", None, 3)?.0;
    let draft = draft("abuse@example.com".into(), Some("peer"), &AUTHOR, &evidence);
    assert!(draft.url().len() < MAX_URL_BYTES);
    let decoded = percent_decode_str(draft.url()).decode_utf8_lossy();
    assert!(decoded.contains("[1970-01-01T00:00:01Z]"));
    assert!(!decoded.contains("[1970-01-01T00:00:02Z]"));
    assert!(!decoded.contains("invalid time"));
    assert_eq!(decoded.chars().filter(|&ch| ch == '🔥').count(), 500);
    assert!(!decoded.contains("secret past limit"));
    Ok(())
}
