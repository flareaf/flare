//! Local index page boundaries and visibility (wireframe 9.6;
//! docs/guidelines/envelopes.md E2–E3; frontend decision 36).

use super::links::{ChatLink, LINK_SCAN_LIMIT, current};
use super::{ChatMedia, MediaTab, PAGE_SIZE, page};
use crate::outcome::AttachmentState;
use crate::store::{
    StoreError,
    history::rows::tests::{OTHER_GROUP, chat, store},
};
use rusqlite::{Connection, params};

fn message(conn: &Connection, chat: &str, id: &str, at: i64, text: &str) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state)
         VALUES (?1, ?2, 0, ?3, ?4, 'received')",
        params![chat, id, text, at],
    )?;
    Ok(())
}

fn file(
    conn: &Connection,
    chat: &str,
    message_id: &str,
    idx: u32,
    media_type: &str,
    waveform: Option<&str>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO attachments (chat_id, message_id, idx, at, media_type, waveform,
                                   name, size, key, digest, sealed_len, state)
         SELECT chat_id, id, ?3, at, ?4, ?5, 'photo.png', 42,
                zeroblob(32), zeroblob(32), 128, 'downloading'
         FROM messages WHERE chat_id = ?1 AND id = ?2",
        params![chat, message_id, idx, media_type, waveform],
    )?;
    Ok(())
}

#[test]
fn attachments_page_across_tied_times_and_within_a_message() -> Result<(), StoreError> {
    let conn = store()?;
    for id in ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h'] {
        let id = id.to_string();
        message(&conn, "local", &id, 5, "")?;
        for idx in 0..9 {
            file(&conn, "local", &id, idx, "IMAGE/PNG", None)?;
        }
    }
    let ChatMedia::Ok {
        items: first,
        links,
        next: Some(next),
    } = page(&conn, "local", MediaTab::Media, None, 6)?
    else {
        return Err(StoreError::Db);
    };
    assert!(links.is_empty());
    assert_eq!(first.len(), PAGE_SIZE);
    assert_eq!(
        first
            .last()
            .map(|item| (item.message_id.as_str(), item.attachment.index)),
        Some(("b", 3))
    );
    assert!(
        first
            .iter()
            .all(|item| item.attachment.state == AttachmentState::Remote)
    );
    let ChatMedia::Ok {
        items: rest,
        next: None,
        ..
    } = page(&conn, "local", MediaTab::Media, Some(&next), 6)?
    else {
        return Err(StoreError::Db);
    };
    let actual = first
        .iter()
        .chain(&rest)
        .map(|item| (item.message_id.as_str(), item.at, item.attachment.index))
        .collect::<Vec<_>>();
    let expected = ["h", "g", "f", "e", "d", "c", "b", "a"]
        .into_iter()
        .flat_map(|id| (0..9).rev().map(move |idx| (id, 5, idx)))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn links_resume_in_text_order_within_the_last_tied_message() -> Result<(), StoreError> {
    let conn = store()?;
    let mut expected = Vec::new();
    for id in ["d", "c", "b", "a:with-delimiter"] {
        let urls: Vec<_> = (0..17)
            .map(|n| format!("https://example.org/{n}"))
            .collect();
        message(&conn, "local", id, 9, &urls.join(" "))?;
        expected.extend(urls.into_iter().map(|url| (id, 9, url)));
    }
    let ChatMedia::Ok {
        items,
        links: first,
        next: Some(next),
    } = page(&conn, "local", MediaTab::Links, None, 10)?
    else {
        return Err(StoreError::Db);
    };
    assert!(items.is_empty());
    assert_eq!(first.len(), PAGE_SIZE);
    let ChatMedia::Ok {
        links: rest,
        next: None,
        ..
    } = page(&conn, "local", MediaTab::Links, Some(&next), 10)?
    else {
        return Err(StoreError::Db);
    };
    let actual = first
        .into_iter()
        .chain(rest)
        .map(|item| (item.target.message_id, item.at, item.target.destination))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        expected
            .into_iter()
            .map(|(id, at, url)| (id.to_owned(), at, url))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn sparse_links_return_a_continuation_after_one_candidate_chunk() -> Result<(), StoreError> {
    let conn = store()?;
    message(&conn, "local", "oldest", 0, "https://example.org/oldest")?;
    for n in 0..LINK_SCAN_LIMIT {
        message(
            &conn,
            "local",
            &format!("candidate-{n:04}"),
            1,
            "xhttps://not-a-link",
        )?;
        message(&conn, "local", &format!("ignored-{n:04}"), 2, "plain text")?;
    }
    let ChatMedia::Ok {
        links: first,
        next: Some(next),
        ..
    } = page(&conn, "local", MediaTab::Links, None, 3)?
    else {
        return Err(StoreError::Db);
    };
    assert!(first.is_empty());
    let ChatMedia::Ok {
        links: rest,
        next: None,
        ..
    } = page(&conn, "local", MediaTab::Links, Some(&next), 3)?
    else {
        return Err(StoreError::Db);
    };
    assert_eq!(
        rest.iter()
            .map(|link| link.target.destination.as_str())
            .collect::<Vec<_>>(),
        ["https://example.org/oldest"]
    );
    Ok(())
}

#[test]
fn index_respects_message_visibility_and_keeps_removed_group_history() -> Result<(), StoreError> {
    let conn = store()?;
    chat(&conn, "other", Some(OTHER_GROUP), "person", "active")?;
    chat(&conn, "own", Some("own-group"), "own", "active")?;
    chat(&conn, "unbound", None, "person", "active")?;
    chat(
        &conn,
        "superseded",
        Some("old-group"),
        "group",
        "superseded",
    )?;
    for id in ["visible", "due", "forgotten", "retracted", "system"] {
        message(&conn, "local", id, 1, &format!("https://example.org/{id}"))?;
        file(&conn, "local", id, 0, "image/png", None)?;
    }
    message(&conn, "other", "due", 50, "https://example.org/other")?;
    file(&conn, "other", "due", 0, "image/png", None)?;
    file(&conn, "local", "visible", 1, "audio/ogg", Some("waveform"))?;
    file(&conn, "local", "visible", 2, "audio/ogg", None)?;
    file(&conn, "local", "visible", 3, "application/pdf", None)?;
    conn.execute_batch(
        "UPDATE chats SET kind = 'group', state = 'removed' WHERE id = 'local';
         UPDATE messages SET expires_at = 2 WHERE chat_id = 'local' AND id = 'due';
         UPDATE messages SET retracted = 1 WHERE id = 'retracted';
         UPDATE messages SET system = '{\"kind\":\"removed\"}' WHERE id = 'system';
         INSERT INTO forgotten (id, at) VALUES ('forgotten', 1);",
    )?;

    for (tab, indices) in [(MediaTab::Media, &[0][..]), (MediaTab::Files, &[3, 2][..])] {
        let ChatMedia::Ok {
            items, next: None, ..
        } = page(&conn, "local", tab, None, 2)?
        else {
            return Err(StoreError::Db);
        };
        assert_eq!(
            items
                .iter()
                .map(|item| item.attachment.index)
                .collect::<Vec<_>>(),
            indices
        );
        assert!(items.iter().all(|item| item.message_id == "visible"));
    }
    let ChatMedia::Ok {
        links, next: None, ..
    } = page(&conn, "local", MediaTab::Links, None, 2)?
    else {
        return Err(StoreError::Db);
    };
    assert_eq!(
        links
            .iter()
            .map(|link| link.target.destination.as_str())
            .collect::<Vec<_>>(),
        ["https://example.org/visible"]
    );
    for chat in ["own", "unbound", "superseded", "missing"] {
        assert_eq!(
            page(&conn, chat, MediaTab::Media, None, 2)?,
            ChatMedia::NotFound
        );
    }
    assert_eq!(
        page(&conn, "local", MediaTab::Media, Some("bad"), 2)?,
        ChatMedia::Failed
    );
    assert_eq!(
        page(&conn, "local", MediaTab::Links, Some("1:visible:20"), 2)?,
        ChatMedia::Failed
    );
    Ok(())
}

#[test]
fn the_index_reads_links_as_the_timeline_does() -> Result<(), StoreError> {
    let conn = store()?;
    let text = "HTTPS://Example.org/a). then https://example.org/a again; `https://code.example/`";
    message(&conn, "local", "prose", 3, text)?;
    message(&conn, "local", "ask", 2, "Which? https://ask.example/")?;
    message(&conn, "local", "card", 1, "https://card.example/")?;
    conn.execute_batch(
        "INSERT INTO asks (chat_id, message_id, asker, from_agent, options, at)
         VALUES ('local', 'ask', zeroblob(32), 1, '[]', 2);
         INSERT INTO cards (chat_id, message_id, name) VALUES ('local', 'card', 'Sam');",
    )?;
    let ChatMedia::Ok {
        links, next: None, ..
    } = page(&conn, "local", MediaTab::Links, None, 4)?
    else {
        return Err(StoreError::Db);
    };
    let projected = super::text_links(&conn, ("local", "prose"), None, text, None, None)?;
    assert_eq!(
        links
            .iter()
            .map(|link| (&link.target, link.host.as_str()))
            .collect::<Vec<_>>(),
        projected
            .iter()
            .map(|link| (&link.target, link.host.as_str()))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        links
            .iter()
            .map(|link| (link.target.occurrence, link.target.destination.as_str()))
            .collect::<Vec<_>>(),
        [(0, "HTTPS://Example.org/a"), (1, "https://example.org/a")]
    );
    assert_eq!(projected[1].start, 29);
    Ok(())
}

#[test]
fn sparse_pages_end_without_repeating_or_missing_a_link() -> Result<(), StoreError> {
    let conn = store()?;
    let mut expected = Vec::new();
    for n in (0..LINK_SCAN_LIMIT * 2 + 40).rev() {
        let id = format!("m-{n:04}");
        let at = (n / 3) as i64;
        if n % 7 == 0 {
            let text = format!("https://example.org/{n} and https://example.org/{n}");
            message(&conn, "local", &id, at, &text)?;
        } else {
            message(&conn, "local", &id, at, "http://")?;
        }
    }
    let mut ids: Vec<_> = (0..LINK_SCAN_LIMIT * 2 + 40)
        .filter(|n| n % 7 == 0)
        .collect();
    ids.sort_by_key(|&n| std::cmp::Reverse((n / 3, format!("m-{n:04}"))));
    for n in ids {
        for occurrence in 0..2 {
            expected.push((format!("m-{n:04}"), occurrence));
        }
    }
    let mut seen = Vec::new();
    let mut before = None;
    for _ in 0..20 {
        let ChatMedia::Ok { links, next, .. } =
            page(&conn, "local", MediaTab::Links, before.as_deref(), 1_000)?
        else {
            return Err(StoreError::Db);
        };
        seen.extend(
            links
                .into_iter()
                .map(|link| (link.target.message_id, link.target.occurrence)),
        );
        before = next;
        if before.is_none() {
            break;
        }
    }
    assert!(before.is_none(), "pagination ends");
    assert_eq!(seen, expected);
    Ok(())
}

#[test]
fn an_action_reopens_the_exact_text_and_occurrence() -> Result<(), StoreError> {
    let conn = store()?;
    let text = "one https://a.example/x two https://b.example/y";
    message(&conn, "local", "m", 5, text)?;
    let links = super::text_links(&conn, ("local", "m"), None, text, None, None)?;
    let second = links[1].target.clone();
    assert_eq!(
        current(&conn, &second, 6)?,
        ChatLink::Current {
            destination: "https://b.example/y".into(),
            open: "https://b.example/y".into(),
        }
    );
    // Edited away and back to the same text: the winning edit differs.
    conn.execute(
        "UPDATE messages SET edited_at = 7, edit_event = 'e2' WHERE id = 'm'",
        [],
    )?;
    assert_eq!(current(&conn, &second, 6)?, ChatLink::Stale);
    let edited = super::text_links(&conn, ("local", "m"), None, text, Some("e2"), None)?;
    assert!(matches!(
        current(&conn, &edited[1].target, 6)?,
        ChatLink::Current { .. }
    ));
    let second = edited[1].target.clone();
    let mut moved = second.clone();
    moved.occurrence = 0;
    assert_eq!(current(&conn, &moved, 6)?, ChatLink::Stale);
    let mut forged = second.clone();
    forged.destination = "https://elsewhere.example/".into();
    assert_eq!(current(&conn, &forged, 6)?, ChatLink::Stale);
    conn.execute(
        "UPDATE messages SET text = ?1 WHERE id = 'm'",
        ["https://b.example/y moved one https://a.example/x"],
    )?;
    assert_eq!(current(&conn, &second, 6)?, ChatLink::Stale);
    conn.execute(
        "UPDATE messages SET text = ?1, expires_at = 6 WHERE id = 'm'",
        [text],
    )?;
    assert_eq!(current(&conn, &second, 6)?, ChatLink::NotFound);
    conn.execute(
        "UPDATE messages SET expires_at = NULL, retracted = 1 WHERE id = 'm'",
        [],
    )?;
    assert_eq!(current(&conn, &second, 6)?, ChatLink::NotFound);
    Ok(())
}
