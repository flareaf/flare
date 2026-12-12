//! Quoted word queries and text-only snippets (wireframe 9.7; text.md T3).

use rusqlite::params;

use super::options::member_key;
use super::*;

#[test]
fn quotes_make_operators_plain_words() {
    assert_eq!(
        fts_query("a OR b").as_deref(),
        Some(r#""a"* AND "OR"* AND "b"*"#)
    );
    assert_eq!(fts_query("NEAR(").as_deref(), Some(r#""NEAR("*"#));
}

#[test]
fn a_quote_in_a_word_is_doubled() {
    assert_eq!(fts_query("say\"hi").as_deref(), Some(r#""say""hi"*"#));
}

#[test]
fn an_empty_query_searches_nothing_and_bounds_apply_at_word_boundaries() {
    assert_eq!(fts_query("  \t"), None);
    let long = "é".repeat(64);
    assert_eq!(fts_query(&format!("{long} extra")), fts_query(&long));
    assert_eq!(fts_query("1 2 3 4 5 6 7 8 9"), fts_query("1 2 3 4 5 6 7 8"));
}

#[test]
fn snippets_preserve_unicode_and_do_not_interpret_markup() {
    let snippet = segments("É… \u{2}Release\u{3} <b>draft</b> \u{2}notes\u{3}");
    assert_eq!(
        snippet,
        [
            Segment {
                text: "É… ".into(),
                hit: false
            },
            Segment {
                text: "Release".into(),
                hit: true
            },
            Segment {
                text: " <b>draft</b> ".into(),
                hit: false
            },
            Segment {
                text: "notes".into(),
                hit: true
            },
        ]
    );
}

#[test]
fn due_text_is_invisible_at_the_deadline_even_before_the_sweep() -> Result<(), StoreError> {
    let store = crate::store::Store::open(std::path::Path::new(":memory:"), &[3; 32])?;
    let conn = store.conn();
    let label = "rôOm";
    let chat_id = "local";
    chats::insert(
        conn,
        &chats::NewChat {
            id: chat_id,
            group_id: Some("room@localhost:4181"),
            mls_group_id: b"room",
            peer_identity: None,
            name_from_invite: Some(label),
            kind: crate::outcome::ChatKind::Group,
        },
        1,
    )?;
    conn.execute(
        "INSERT INTO messages (chat_id, id, mine, text, at, state, expires_at)
        VALUES (?1, 'ephemeral', 1, 'the ephemeral message', 1, 'sent', 101)",
        [chat_id],
    )?;
    assert_eq!(named_chats(conn, "RÔOM")?, [chat_id]);
    let query = fts_query("ephem").ok_or(StoreError::Db)?;
    let scope = Scope {
        limit: PAGE,
        ..Scope::default()
    };
    assert_eq!(
        hits(conn, &query, &scope, 100)?.0[0].message_id,
        "ephemeral"
    );
    assert!(hits(conn, &query, &scope, 101)?.0.is_empty());
    Ok(())
}

fn page(
    conn: &rusqlite::Connection,
    options: &SearchOptions,
    now: u64,
) -> Result<(Vec<String>, Option<String>), StoreError> {
    let mut scope = checked(options).ok_or(StoreError::Db)?;
    bind_sender(conn, &mut scope, options.sender.as_ref())?;
    let (found, next) = hits(conn, &fts_query("plan").ok_or(StoreError::Db)?, &scope, now)?;
    let ids = found.into_iter().map(|hit| hit.message_id).collect();
    Ok((ids, next.map(Cursor::text)))
}

#[test]
fn scoped_pages_respect_sender_date_and_expiry() -> Result<(), StoreError> {
    let store = crate::store::Store::open(std::path::Path::new(":memory:"), &[3; 32])?;
    let conn = store.conn();
    let (ben, cy) = ([2u8; 32], [4u8; 32]);
    for (id, group) in [
        ("room", "room@localhost:4181"),
        ("gone", "gone@localhost:4181"),
    ] {
        chats::insert(
            conn,
            &chats::NewChat {
                id,
                group_id: Some(group),
                mls_group_id: id.as_bytes(),
                peer_identity: None,
                name_from_invite: None,
                kind: crate::outcome::ChatKind::Group,
            },
            1,
        )?;
        conn.execute(
            "INSERT INTO members (chat_id, identity, kind, admin) VALUES (?1, ?2, 'person', 0)",
            params![id, ben.as_slice()],
        )?;
    }
    chats::set_state(conn, "gone", chats::ChatState::Superseded)?;
    // Arrival order is insertion order; equal and shuffled sent times.
    for (chat, id, sender, at, retracted, expires) in [
        ("room", "mine", None, 100, false, None),
        ("room", "ben-a", Some(ben), 100, false, None),
        ("room", "due", Some(ben), 150, false, Some(500)),
        ("room", "ben-b", Some(ben), 200, false, None),
        ("room", "gone-words", Some(ben), 300, true, None),
        ("gone", "hidden", Some(ben), 110, false, None),
        ("room", "cy", Some(cy), 120, false, None),
    ] {
        conn.execute(
            "INSERT INTO messages (chat_id, id, mine, text, at, state, sender, retracted, expires_at)
             VALUES (?1, ?2, ?3, 'the plan', ?4, 'received', ?5, ?6, ?7)",
            params![chat, id, sender.is_none(), at, sender.map(|k| k.to_vec()), retracted, expires],
        )?;
    }
    let all = |before: Option<String>| SearchOptions {
        before,
        limit: Some(2),
        ..SearchOptions::default()
    };
    let (first, next) = page(conn, &all(None), 1_000)?;
    assert_eq!(first, ["cy", "ben-b"]);
    let (second, next) = page(conn, &all(next), 1_000)?;
    assert_eq!(second, ["ben-a", "mine"]);
    assert_eq!(next, None);
    let last = crate::store::messages::get(conn, "room", "mine")?.ok_or(StoreError::Db)?;
    let after_last = Some(Cursor::of(&last).text());
    assert_eq!(page(conn, &all(after_last), 1_000)?, (Vec::new(), None));
    // The deadline hides a row before the sweeper deletes it.
    assert_eq!(page(conn, &all(None), 499)?.0, ["cy", "ben-b"]);
    let (with_due, _) = page(conn, &SearchOptions::default(), 499)?;
    assert_eq!(with_due, ["cy", "ben-b", "due", "ben-a", "mine"]);

    let scoped = |sender, from_ms, until_ms| SearchOptions {
        chat_id: Some("room".into()),
        sender,
        from_ms,
        until_ms,
        ..SearchOptions::default()
    };
    assert_eq!(
        page(conn, &scoped(Some(SearchSender::Me), None, None), 1_000)?.0,
        ["mine"]
    );
    let member = SearchSender::Member {
        id: member_id(&ben),
    };
    assert_eq!(
        page(conn, &scoped(Some(member), None, None), 1_000)?.0,
        ["ben-b", "ben-a"]
    );
    let window = scoped(None, Some(100), Some(200));
    assert_eq!(page(conn, &window, 1_000)?.0, ["cy", "ben-a", "mine"]);
    let hidden = SearchOptions {
        chat_id: Some("gone".into()),
        ..SearchOptions::default()
    };
    assert_eq!(page(conn, &hidden, 1_000)?, (Vec::new(), None));
    // Cy wrote here without a roster row: matched on the hits themselves.
    assert_eq!(member_key(conn, Some("room"), &member_id(&cy))?, None);
    let off_roster = |key: &[u8; 32]| {
        scoped(
            Some(SearchSender::Member { id: member_id(key) }),
            None,
            None,
        )
    };
    assert_eq!(page(conn, &off_roster(&cy), 1_000)?.0, ["cy"]);
    assert_eq!(
        page(conn, &off_roster(&[9; 32]), 1_000)?,
        (Vec::new(), None)
    );

    for malformed in [
        scoped(None, Some(200), Some(100)),
        scoped(Some(SearchSender::Member { id: "Ben".into() }), None, None),
        SearchOptions {
            before: Some("later".into()),
            ..SearchOptions::default()
        },
        SearchOptions {
            from_ms: Some(u64::MAX),
            ..SearchOptions::default()
        },
    ] {
        assert!(checked(&malformed).is_none());
    }
    let clamp = |limit| {
        let options = SearchOptions {
            limit: Some(limit),
            ..SearchOptions::default()
        };
        checked(&options).map(|scope| scope.limit)
    };
    assert_eq!((clamp(0), clamp(5_000)), (Some(1), Some(MAX_PAGE)));
    Ok(())
}

#[test]
fn a_departed_author_in_imported_history_is_a_sender() -> Result<(), StoreError> {
    let store = crate::store::Store::open(std::path::Path::new(":memory:"), &[3; 32])?;
    let conn = store.conn();
    let (ben, dan) = ([2u8; 32], [6u8; 32]);
    chats::insert(
        conn,
        &chats::NewChat {
            id: "room",
            group_id: Some("room@localhost:4181"),
            mls_group_id: b"room",
            peer_identity: None,
            name_from_invite: None,
            kind: crate::outcome::ChatKind::Group,
        },
        1,
    )?;
    conn.execute(
        "INSERT INTO members (chat_id, identity, kind, admin) VALUES ('room', ?1, 'person', 0)",
        [ben.as_slice()],
    )?;
    // Dan left before this device joined; only imported history names him.
    for (rowid, id, sender) in [(-2, "dan-old", dan), (-1, "ben-old", ben)] {
        conn.execute(
            "INSERT INTO messages (rowid, chat_id, id, mine, text, at, state, sender)
             VALUES (?1, 'room', ?2, 0, 'the plan', 1, 'received', ?3)",
            params![rowid, id, sender.as_slice()],
        )?;
    }
    let by = |key: &[u8; 32]| SearchOptions {
        chat_id: Some("room".into()),
        sender: Some(SearchSender::Member { id: member_id(key) }),
        limit: Some(1),
        ..SearchOptions::default()
    };
    assert_eq!(
        page(conn, &by(&dan), 1_000)?,
        (vec!["dan-old".into()], None)
    );
    assert_eq!(
        page(conn, &by(&ben), 1_000)?,
        (vec!["ben-old".into()], None)
    );
    Ok(())
}

#[test]
fn an_off_roster_author_costs_a_fixed_budget_per_call() -> Result<(), StoreError> {
    let store = crate::store::Store::open(std::path::Path::new(":memory:"), &[3; 32])?;
    let conn = store.conn();
    let (ben, dan) = ([2u8; 32], [6u8; 32]);
    chats::insert(
        conn,
        &chats::NewChat {
            id: "room",
            group_id: Some("room@localhost:4181"),
            mls_group_id: b"room",
            peer_identity: None,
            name_from_invite: None,
            kind: crate::outcome::ChatKind::Group,
        },
        1,
    )?;
    conn.execute(
        "INSERT INTO members (chat_id, identity, kind, admin) VALUES ('room', ?1, 'person', 0)",
        [ben.as_slice()],
    )?;
    // A common word in many rows, a rare author off the roster.
    let total = 2 * AUTHOR_BUDGET + 500;
    let rare = [10, 1_003, 2_350, 2_400];
    let mut insert = conn.prepare(
        "INSERT INTO messages (chat_id, id, mine, text, at, state, sender)
         VALUES ('room', ?1, 0, 'the plan', 1, 'received', ?2)",
    )?;
    for n in 0..total {
        let sender = if rare.contains(&n) { dan } else { ben };
        insert.execute(params![format!("m{n}"), sender.as_slice()])?;
    }
    let cursor_at = |n: usize| -> Result<String, StoreError> {
        let row = crate::store::messages::get(conn, "room", &format!("m{n}"))?;
        Ok(Cursor::of(&row.ok_or(StoreError::Db)?).text())
    };
    let by = |key: &[u8; 32], before: Option<String>| SearchOptions {
        sender: Some(SearchSender::Member { id: member_id(key) }),
        before,
        limit: Some(1),
        ..SearchOptions::default()
    };
    // Nobody writes as [9; 32]: each call examines exactly the budget.
    let (found, next) = page(conn, &by(&[9; 32], None), 1_000)?;
    assert!(found.is_empty());
    assert_eq!(next, Some(cursor_at(total - AUTHOR_BUDGET)?));
    let (found, next) = page(conn, &by(&[9; 32], next), 1_000)?;
    assert!(found.is_empty());
    assert_eq!(next, Some(cursor_at(total - 2 * AUTHOR_BUDGET)?));
    assert_eq!(page(conn, &by(&[9; 32], next), 1_000)?, (Vec::new(), None));

    // Walking the cursors finds each of Dan's rows once, newest first.
    let (mut seen, mut next, mut calls) = (Vec::new(), None, 0);
    loop {
        let (mut found, after) = page(conn, &by(&dan, next), 1_000)?;
        seen.append(&mut found);
        calls += 1;
        match after {
            Some(cursor) => next = Some(cursor),
            None => break,
        }
    }
    assert_eq!(seen, ["m2400", "m2350", "m1003", "m10"]);
    assert!(calls <= rare.len() + total.div_ceil(AUTHOR_BUDGET));
    Ok(())
}
