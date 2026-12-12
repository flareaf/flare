//! Scope hold identities and keep sponsor decisions ahead of delayed holds
//! (ARCHITECTURE.md §6; docs/guidelines/envelopes.md E2).

use rusqlite::Connection;

use super::*;
use crate::outcome::ChatKind;
use crate::store::{agents, chats, members, schema};

const ME: [u8; 32] = [7; 32];
const HOST_ID: &str = "same-host-id";

fn database() -> Result<Connection, StoreError> {
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    schema::migrate(&mut conn)?;
    for (private, key) in [("private-a", [1; 32]), ("private-b", [2; 32])] {
        chats::insert(
            &conn,
            &chats::NewChat {
                id: private,
                mls_group_id: &key,
                group_id: Some(private),
                peer_identity: Some(&key),
                name_from_invite: None,
                kind: ChatKind::Agent,
            },
            1,
        )?;
        agents::upsert(
            &conn,
            &agents::StoredAgent {
                id: format!("agent-{private}"),
                key,
                label: private.into(),
                card: None,
                envelope: None,
                chat_id: Some(private.into()),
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
            &conn,
            private,
            &[],
            &[
                members::Member {
                    identity: ME,
                    name: None,
                    kind: members::MemberKind::Person,
                    admin: true,
                },
                members::Member {
                    identity: key,
                    name: None,
                    kind: members::MemberKind::Agent,
                    admin: false,
                },
            ],
            1,
        )?;
    }
    chats::insert(
        &conn,
        &chats::NewChat {
            id: "target",
            mls_group_id: &[3; 32],
            group_id: Some("target"),
            peer_identity: None,
            name_from_invite: None,
            kind: ChatKind::Group,
        },
        1,
    )?;
    Ok(conn)
}

fn request(conn: &Connection, private_chat: &str, at: u64) -> Result<bool, StoreError> {
    open(
        conn,
        Hold {
            private_chat,
            host_id: HOST_ID,
            target_chat: "target",
            content: &HeldContent::Text {
                body: format!("Preview from {private_chat}"),
                chars: 22,
                links: 0,
            },
            at,
        },
    )
}

#[test]
fn same_host_id_in_two_rooms_remains_two_local_actions() -> Result<(), StoreError> {
    let conn = database()?;
    assert!(request(&conn, "private-a", 1)?);
    assert!(request(&conn, "private-b", 2)?);
    assert!(!request(&conn, "private-a", 3)?);
    assert!(needing(&conn, &[8; 32], 5, i64::MIN)?.is_empty());
    let items = needing(&conn, &ME, 5, i64::MIN)?;
    let [
        NeedsYouItem::HeldSend {
            send_id: newer,
            at: 2,
            ..
        },
        NeedsYouItem::HeldSend {
            send_id: older,
            at: 1,
            ..
        },
    ] = items.as_slice()
    else {
        return Err(StoreError::Db);
    };
    assert_ne!(newer, older);
    assert!(by_local_id(&conn, HOST_ID)?.is_none());
    let hold = by_local_id(&conn, older)?.ok_or(StoreError::Db)?;
    assert_eq!(hold.private_chat, "private-a");
    assert!(settle(&conn, &hold.private_chat, &hold.host_id, true)?);
    assert!(!settle(&conn, &hold.private_chat, &hold.host_id, false)?);
    assert!(by_local_id(&conn, older)?.is_none());
    assert_eq!(
        by_local_id(&conn, newer)?
            .ok_or(StoreError::Db)?
            .private_chat,
        "private-b"
    );
    Ok(())
}

#[test]
fn verdict_before_hold_prevents_reopening_only_in_its_own_room() -> Result<(), StoreError> {
    let conn = database()?;
    assert!(!settle(&conn, "private-a", HOST_ID, false)?);
    assert!(!request(&conn, "private-a", 42)?);
    assert!(request(&conn, "private-b", 42)?);
    assert!(matches!(
        needing(&conn, &ME, 10, i64::MIN)?.as_slice(),
        [NeedsYouItem::HeldSend { agent_label, at: 42, .. }] if agent_label == "private-b"
    ));
    Ok(())
}

#[test]
fn settings_replay_cannot_change_the_winning_sibling_write() -> Result<(), StoreError> {
    for order in [[("a", false), ("b", true)], [("b", true), ("a", false)]] {
        let conn = database()?;
        for (id, mentions_only) in order.into_iter().cycle().take(4) {
            setting_put(
                &conn,
                SettingWrite {
                    agent: &[1; 32],
                    chat: "target",
                    at: 42,
                    id,
                    setting: &AgentChatSetting {
                        send_without_asking: true,
                        without_asking_until: Some(60),
                        mentions_only,
                    },
                },
            )?;
        }
        let (setting, _) = setting_get(&conn, &[1; 32], "target")?.ok_or(StoreError::Db)?;
        assert!(setting.mentions_only);
    }
    Ok(())
}
