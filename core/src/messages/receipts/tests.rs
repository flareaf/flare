//! Receipt eligibility and delayed send suppression (Q13, E2, delivery.md D2).

use std::path::Path;

use super::*;
use crate::content::SyncSetting;
use crate::store::{
    Store,
    members::{self, Member, MemberKind},
    settings,
};

const ME: [u8; 32] = [0; 32];

fn text(conn: &Connection, mine: bool) -> Result<messages::Stored, StoreError> {
    messages::insert(
        conn,
        "group",
        messages::Message {
            id: new_id(),
            mine,
            text: "The text".to_owned(),
            at: 1,
            state: if mine {
                messages::State::Sent
            } else {
                messages::State::Received
            },
            system: None,
            sender: (!mine).then_some([1; 32]),
            reply_to: None,
            forwarded: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
            mentions_me: false,
        },
    )?
    .ok_or(StoreError::Db)
}

#[test]
fn groups_at_the_boundary_both_send_and_show_receipts() -> Result<(), StoreError> {
    for people in [32_u8, 33] {
        let store = Store::open(Path::new(":memory:"), &ME)?;
        let conn = store.conn();
        chats::insert(
            conn,
            &chats::NewChat {
                id: "group",
                mls_group_id: b"room",
                group_id: Some("group@localhost:4181"),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            1,
        )?;
        let roster: Vec<_> = (0..people)
            .map(|number| Member {
                identity: [number; 32],
                name: None,
                kind: MemberKind::Person,
                admin: number == 0,
            })
            .collect();
        members::replace_all(conn, "group", &[], &roster, 1)?;
        let chat = chats::by_id(conn, "group")?.ok_or(StoreError::Db)?;
        assert_eq!(chat.people, u32::from(people));
        let sent = text(conn, true)?;
        let incoming = text(conn, false)?;
        let advanced = reads::advance(conn, &chat.id)?.ok_or(StoreError::Db)?;
        let queued = after_read(conn, &chat, advanced)?;
        let pending = outbox::due(conn, unix_seconds())?;

        for reader in roster.iter().skip(1) {
            receipts::record(conn, &chat.id, &reader.identity, &sent.message.id, 2)?;
        }
        let mut projected = [crate::chats::message(&sent, &members::Names::new(), &ME)];
        state_of(conn, &chat, &ME, &mut projected)?;
        if people == 32 {
            assert!(queued);
            assert_eq!(pending.len(), 1);
            let entry = outbox::get(conn, pending[0].seq)?.ok_or(StoreError::Db)?;
            let plaintext = entry.plaintext.as_deref().ok_or(StoreError::Db)?;
            let envelope = Envelope::from_bytes(plaintext).map_err(|_| StoreError::Db)?;
            assert_eq!(
                envelope.body,
                Body::Receipt {
                    read_through: incoming.message.id
                }
            );
            assert_eq!(projected[0].state, MessageState::Read);
            assert_eq!(projected[0].read_at, Some(2));
            assert!(!disallowed_outbox(conn, &chat, plaintext)?);

            settings::put(
                conn,
                super::super::privacy::READ_RECEIPTS,
                &SyncSetting {
                    value: "off".to_owned(),
                    at: 10,
                    credential: String::new(),
                    signature: String::new(),
                },
                &ME,
            )?;
            assert!(disallowed_outbox(conn, &chat, plaintext)?);
            let mut hidden = [crate::chats::message(&sent, &members::Names::new(), &ME)];
            state_of(conn, &chat, &ME, &mut hidden)?;
            assert_eq!(hidden[0].state, MessageState::Sent);
            assert_eq!(hidden[0].read_at, None);
        } else {
            assert!(!queued);
            assert!(pending.is_empty());
            assert_eq!(projected[0].state, MessageState::Sent);
            assert_eq!(projected[0].read_at, None);
        }
    }
    Ok(())
}
