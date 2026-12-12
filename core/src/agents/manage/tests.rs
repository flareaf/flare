//! Scoped room projection distinguishes consent from MLS membership
//! (docs/guidelines/agents.md A3–A5; docs/guidelines/app.md F3, F6).

use super::{agent_activity, b64url, chats, scoped_chats};
use crate::outcome::{AgentChatSetting, AgentRoom, ChatKind};
use crate::store::{Store, StoreError, agents, members};

#[test]
fn scoped_rooms_keep_settings_without_inventing_membership() -> Result<(), StoreError> {
    let dir = tempfile::tempdir().map_err(|_| StoreError::Db)?;
    let store = Store::open(&dir.path().join("flare.db"), &[42; 32])?;
    let conn = store.conn();
    let key = [9; 32];
    let other = [8; 32];
    let ids = [[1; 32], [2; 32], [3; 32]];
    for (chat, group, kind) in [
        ("joined", &ids[0], ChatKind::Group),
        ("pending", &ids[1], ChatKind::Person),
        ("private", &ids[2], ChatKind::Agent),
    ] {
        chats::insert(
            conn,
            &chats::NewChat {
                id: chat,
                mls_group_id: group,
                group_id: Some(chat),
                peer_identity: None,
                name_from_invite: (chat == "pending").then_some("Peer"),
                kind,
            },
            1,
        )?;
    }
    agents::upsert(
        conn,
        &agents::StoredAgent {
            id: "agent".into(),
            key,
            label: "Agent".into(),
            card: None,
            envelope: None,
            chat_id: Some("private".into()),
            state: agents::State::Active,
            needs_renewal: false,
            expires_at: 90_000,
            last_seen_at: None,
            approved_on: String::new(),
            tried_at: None,
            created_at: 1,
        },
    )?;
    let member = members::Member {
        identity: key,
        name: None,
        kind: members::MemberKind::Agent,
        admin: false,
    };
    members::replace_all(conn, "joined", &[], std::slice::from_ref(&member), 1)?;
    members::replace_all(
        conn,
        "pending",
        &[],
        &[
            members::Member {
                kind: members::MemberKind::Person,
                ..member.clone()
            },
            members::Member {
                identity: other,
                ..member.clone()
            },
        ],
        1,
    )?;
    let setting = AgentChatSetting {
        send_without_asking: true,
        without_asking_until: Some(86_400),
        mentions_only: true,
    };
    agent_activity::setting_put(
        conn,
        agent_activity::SettingWrite {
            agent: &key,
            chat: "pending",
            setting: &setting,
            at: 1,
            id: "decision",
        },
    )?;
    let groups = ids.map(|group| b64url(&group));
    let mut expected = [
        AgentRoom {
            chat_id: "joined".into(),
            present: true,
            name: None,
            setting: None,
        },
        AgentRoom {
            chat_id: "pending".into(),
            present: false,
            name: Some("Peer".into()),
            setting: Some(setting),
        },
    ];
    assert_eq!(scoped_chats(conn, &groups, &key)?, expected);
    chats::set_state(conn, "joined", chats::ChatState::Removed)?;
    expected[0].present = false;
    assert_eq!(scoped_chats(conn, &groups, &key)?, expected);
    chats::set_state(conn, "joined", chats::ChatState::Active)?;
    members::replace_all(conn, "joined", &[member], &[], 2)?;
    assert_eq!(scoped_chats(conn, &groups, &key)?, expected);
    Ok(())
}
