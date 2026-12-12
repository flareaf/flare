//! Lock-screen copy, live policy, and device-local delivery dedupe (E3; 7.5).

use super::*;
use crate::outcome::{HeldContent, NeedsYouItem};
use crate::store::{Store, agent_activity, agents, asks, members, messages};
use std::path::Path;

mod mute_update;
mod needs_preview;

const ME: [u8; 32] = [7; 32];
const PEER: [u8; 32] = [8; 32];
const GROUP: &str = "room@cell.test";
const ROOM: &str = "room";

fn room(kind: ChatKind) -> Result<Store, StoreError> {
    let store = Store::open(Path::new(":memory:"), &[9; 32])?;
    chats::insert(
        store.conn(),
        &chats::NewChat {
            id: ROOM,
            mls_group_id: b"room",
            group_id: Some(GROUP),
            peer_identity: Some(&PEER),
            name_from_invite: Some("Ana"),
            kind,
        },
        1,
    )?;
    Ok(store)
}

fn put(
    conn: &Connection,
    id: &str,
    text: &str,
    mentions_me: bool,
) -> Result<messages::Stored, StoreError> {
    messages::insert(
        conn,
        ROOM,
        messages::Message {
            id: id.into(),
            mine: false,
            text: text.into(),
            at: crate::clock::unix_millis(),
            state: messages::State::Received,
            system: None,
            sender: Some(PEER),
            reply_to: None,
            forwarded: false,
            mentions_me,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
        },
    )?
    .ok_or(StoreError::Db)
}

fn event(stored: &messages::Stored) -> Event {
    let mut names = members::Names::new();
    names.insert(PEER, Some("Ana".into()));
    Event::MessagesChanged {
        chat_id: ROOM.into(),
        messages: vec![crate::chats::message(stored, &names, &ME)],
    }
}

fn after(
    store: &mut Store,
    before: Before,
    events: &[Event],
) -> Result<Vec<Notification>, StoreError> {
    store.tx(|tx| Renderer::after_store(tx, before, events, &ME, false))
}

#[test]
fn each_preview_draws_its_exact_text() -> Result<(), StoreError> {
    let mut store = room(ChatKind::Group)?;
    store
        .conn()
        .execute("UPDATE chats SET name = 'Lunch' WHERE id = 'room'", [])?;
    for (id, preview, title, body) in [
        ("a", Preview::NameAndMessage, "Lunch", "Ana: running late"),
        ("b", Preview::NameOnly, "Lunch", "New message"),
        ("c", Preview::NewMessage, "Flare", "New message"),
    ] {
        let before = Before::read(store.conn())?;
        let row = put(store.conn(), id, "running late", false)?;
        // The setting can change without restarting the followed stream.
        rows::set_preview_agents(store.conn(), preview, true)?;
        let notifications = after(&mut store, before, &[event(&row)])?;
        assert_eq!(
            notifications,
            [Notification {
                id: id.into(),
                native_id: native_id(id),
                chat_id: ROOM.into(),
                title: title.into(),
                body: body.into(),
                update_only: false,
                kind: NotificationKind::Message,
            }]
        );
    }
    Ok(())
}

#[test]
fn clip_keeps_exact_boundary_and_counts_the_ellipsis() {
    let text = "🙂".repeat(180);
    assert_eq!(clipped([text.as_str()]), text);
    assert_eq!(clipped(["A: ", &text]), format!("A: {}…", "🙂".repeat(176)));
    let long = format!("{text}x");
    assert_eq!(clipped([&long]), format!("{}…", "🙂".repeat(179)));
}

fn policy(conn: &Connection, value: &str, at: u64) -> Result<(), StoreError> {
    let hash = crate::codec::sha256(GROUP.as_bytes());
    let key = format!(
        "notify_{}",
        hash[..28]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let setting = crate::content::SyncSetting {
        value: value.into(),
        at,
        credential: String::new(),
        signature: String::new(),
    };
    assert!(crate::store::settings::put(conn, &key, &setting, &ME)?);
    Ok(())
}

#[test]
fn current_level_gates_mentions_and_mute_wins() -> Result<(), StoreError> {
    let mut store = room(ChatKind::Person)?;
    let cases = [
        ("mentions", false, false),
        ("mentions", true, true),
        ("none", true, false),
        ("all", false, true),
    ];
    for (i, (level, mentioned, draws)) in cases.into_iter().enumerate() {
        let before = Before::read(store.conn())?;
        let id = i.to_string();
        let row = put(store.conn(), &id, "here", mentioned)?;
        policy(store.conn(), level, i as u64 + 1)?;
        let notifications = after(&mut store, before, &[event(&row)])?;
        if draws {
            assert!(
                matches!(notifications.as_slice(), [one] if one.id == id && one.title == "Ana" && one.body == "here")
            );
        } else {
            assert!(
                notifications.is_empty(),
                "{level} accepted mentioned={mentioned}"
            );
        }
    }
    Ok(())
}

#[test]
fn cursor_advances_for_a_muted_arrival_and_an_edit_keeps_its_order() -> Result<(), StoreError> {
    let mut store = room(ChatKind::Person)?;
    policy(store.conn(), "none", 1)?;
    let before = Before::read(store.conn())?;
    let row = put(store.conn(), "same", "original", false)?;
    assert!(after(&mut store, before, &[event(&row)])?.is_empty());
    assert_eq!(rows::get(store.conn())?.notified_order, row.rowid);
    policy(store.conn(), "all", 2)?;
    let next_mode = Before::read(store.conn())?;
    store
        .conn()
        .execute("UPDATE messages SET text = 'revised' WHERE id = 'same'", [])?;
    let edited = messages::get(store.conn(), ROOM, "same")?.ok_or(StoreError::Db)?;
    assert_eq!(edited.rowid, row.rowid);
    assert!(after(&mut store, next_mode, &[event(&edited)])?.is_empty());
    store
        .conn()
        .execute("DELETE FROM messages WHERE id = 'same'", [])?;
    let before = Before::read(store.conn())?;
    let following = put(store.conn(), "next", "next", false)?;
    assert!(
        matches!(after(&mut store, before, &[event(&following)])?.as_slice(), [one] if one.id == "next")
    );
    rows::set_notified(store.conn(), row.rowid)?;
    assert_eq!(rows::get(store.conn())?.notified_order, following.rowid);
    Ok(())
}

fn private_room(conn: &Connection) -> Result<(), StoreError> {
    chats::insert(
        conn,
        &chats::NewChat {
            id: "private",
            mls_group_id: &[1],
            group_id: Some("private@cell.test"),
            peer_identity: Some(&PEER),
            name_from_invite: None,
            kind: ChatKind::Agent,
        },
        1,
    )?;
    agents::upsert(
        conn,
        &agents::StoredAgent {
            id: "bot".into(),
            key: PEER,
            label: "Deploybot".into(),
            card: None,
            envelope: None,
            chat_id: Some("private".into()),
            state: agents::State::Active,
            needs_renewal: false,
            expires_at: i64::MAX as u64,
            last_seen_at: None,
            approved_on: String::new(),
            tried_at: None,
            created_at: 1,
        },
    )?;
    members::replace_all(
        conn,
        "private",
        &[],
        &[
            members::Member {
                identity: ME,
                name: None,
                kind: members::MemberKind::Person,
                admin: true,
            },
            members::Member {
                identity: PEER,
                name: None,
                kind: members::MemberKind::Agent,
                admin: false,
            },
        ],
        1,
    )?;
    Ok(())
}

#[test]
fn needs_you_replays_across_modes_draw_neither_an_old_ask_nor_an_open_hold()
-> Result<(), StoreError> {
    let mut store = room(ChatKind::Person)?;
    private_room(store.conn())?;
    let before = Before::read(store.conn())?;
    let row = put(store.conn(), "ask", "Vote?", false)?;
    asks::insert(
        store.conn(),
        ROOM,
        &row.message,
        &PEER,
        false,
        &["Yes".into(), "No".into()],
    )?;
    let chat = chats::by_id(store.conn(), ROOM)?.ok_or(StoreError::Db)?;
    let mut names = members::Names::new();
    names.insert(PEER, Some("Ana".into()));
    let message = crate::chats::message_for(store.conn(), &chat, &row, &names, &ME)?;
    let asks = after(
        &mut store,
        before,
        &[
            Event::MessagesChanged {
                chat_id: ROOM.into(),
                messages: vec![message],
            },
            Event::NeedsYouChanged,
        ],
    )?;
    assert!(matches!(
        asks.as_slice(),
        [one] if matches!(&one.kind, NotificationKind::Ask { ask_id, options }
            if ask_id == "ask" && options.as_slice() == ["Yes", "No"])
    ));
    let before = Before::read(store.conn())?;
    let hold = agent_activity::Hold {
        private_chat: "private",
        host_id: "wire-id",
        target_chat: ROOM,
        at: 1,
        content: &HeldContent::Text {
            body: "Send the report".into(),
            chars: 15,
            links: 0,
        },
    };
    assert!(agent_activity::open(store.conn(), hold)?);
    let held = after(&mut store, before, &[Event::NeedsYouChanged])?;
    assert!(matches!(
        held.as_slice(),
        [one] if one.id != "wire-id" &&
            matches!(&one.kind, NotificationKind::HeldSend { send_id, actions: true } if send_id == &one.id)
    ));
    let next_mode = Before::read(store.conn())?;
    assert!(after(&mut store, next_mode, &[Event::NeedsYouChanged])?.is_empty());
    Ok(())
}

#[test]
fn fresh_needs_are_not_displaced_by_a_full_cover_and_obey_chat_mute() -> Result<(), StoreError> {
    let mut store = room(ChatKind::Person)?;
    private_room(store.conn())?;
    let content = HeldContent::Text {
        body: "Ready".into(),
        chars: 5,
        links: 0,
    };
    for id in 0..50 {
        agent_activity::open(
            store.conn(),
            agent_activity::Hold {
                private_chat: "private",
                host_id: &format!("earlier-{id}"),
                target_chat: ROOM,
                at: 2,
                content: &content,
            },
        )?;
    }
    let before = Before::read(store.conn())?;
    let question = put(store.conn(), "new-question", "New question", false)?;
    asks::insert(
        store.conn(),
        ROOM,
        &question.message,
        &PEER,
        false,
        &["Yes".into(), "No".into()],
    )?;
    let notifications = after(&mut store, before, &[Event::NeedsYouChanged])?;
    assert!(matches!(notifications.as_slice(), [only] if only.id == "new-question"));

    policy(store.conn(), "none", 1)?;
    let before = Before::read(store.conn())?;
    agent_activity::open(
        store.conn(),
        agent_activity::Hold {
            private_chat: "private",
            host_id: "muted-hold",
            target_chat: ROOM,
            at: 1,
            content: &content,
        },
    )?;
    let question = put(store.conn(), "muted-question", "Muted question", false)?;
    asks::insert(
        store.conn(),
        ROOM,
        &question.message,
        &PEER,
        false,
        &["Yes".into(), "No".into()],
    )?;
    assert!(after(&mut store, before, &[Event::NeedsYouChanged])?.is_empty());
    Ok(())
}

#[test]
fn native_id_contract_covers_ascii_and_utf8() {
    assert_eq!(native_id("foobar"), 1_067_252_072);
    assert_eq!(native_id("🔥"), 949_541_387);
    for id in 0..10_000 {
        assert!(native_id(&id.to_string()) >= 0);
    }
}

#[test]
fn permission_answer_does_not_overwrite_preview_and_badge_counts_unread_only()
-> Result<(), StoreError> {
    let store = room(ChatKind::Person)?;
    let conn = store.conn();
    rows::set_preview_agents(conn, Preview::NameOnly, false)?;
    rows::set_asked(conn)?;
    let settings = rows::get(conn)?;
    assert_eq!(
        (settings.preview, settings.agents, settings.asked),
        (Preview::NameOnly, false, true)
    );
    let read = put(conn, "read", "Already read", false)?;
    conn.execute(
        "UPDATE chats SET read_rowid = ?1 WHERE id = 'room'",
        [read.rowid],
    )?;
    put(conn, "unread", "New", false)?;
    put(conn, "own", "My own", false)?;
    conn.execute("UPDATE messages SET mine = 1 WHERE id = 'own'", [])?;
    assert_eq!(rows::unread_total(conn)?, 1);
    Ok(())
}
