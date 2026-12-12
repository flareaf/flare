//! Local expiry and settings authority (ARCHITECTURE.md D10 and §8; E4).

use std::path::Path;

use super::*;
use crate::mls::Who;
use crate::store::Store;

#[test]
fn a_non_admin_cannot_set_the_timer_in_an_admins_group() {
    let admin = [1; 32];
    let person = [2; 32];
    let mut state = GroupState::new("Room", &admin, 2);
    state.change_settings = Who::Admins;
    assert!(may_set(ChatKind::Group, Some(&state), &admin));
    assert!(!may_set(ChatKind::Group, Some(&state), &person));
    assert!(!may_set(ChatKind::Group, None, &admin));
    assert!(may_set(ChatKind::Person, None, &person));
}

#[test]
fn expiry_erases_queued_edits_and_reactions_and_does_not_revive_on_replay() -> Result<(), StoreError>
{
    let mut store = Store::open(Path::new(":memory:"), &[1; 32])?;
    store.tx(|tx| {
        let chat = "room";
        chats::insert(
            tx,
            &chats::NewChat {
                id: chat,
                mls_group_id: b"room",
                group_id: Some("room@localhost:4181"),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            1,
        )?;
        assert!(timer::set(tx, chat, Some(2), 10, &new_id())?);
        let id = new_id();
        let row = messages::Message {
            id: id.clone(),
            mine: true,
            text: "The original".into(),
            at: 1_000,
            state: messages::State::Sent,
            system: None,
            sender: None,
            reply_to: None,
            forwarded: false,
            edited_at: None,
            edit_event: None,
            retracted: false,
            expires_at: None,
            mentions_me: false,
        };
        let stored = messages::insert(tx, chat, row.clone())?.ok_or(StoreError::Db)?;
        assert_eq!(stored.message.expires_at, Some(3_000));
        queue_edit_or_reaction(
            tx,
            chat,
            Body::Edit {
                target: id.clone(),
                body: "The revision".into(),
            },
        )?;
        queue_edit_or_reaction(
            tx,
            chat,
            Body::Reaction {
                target: id.clone(),
                emoji: "👍".into(),
                remove: false,
            },
        )?;
        assert!(sweep(tx, 2_999)?.is_empty());
        assert_eq!(outbox::due(tx, unix_seconds())?.len(), 2);
        assert_eq!(
            sweep(tx, 3_000)?,
            vec![
                Event::MessagesRemoved {
                    chat_id: chat.into(),
                    message_ids: vec![id.clone()]
                },
                Event::ChatsChanged,
            ]
        );
        assert!(outbox::due(tx, unix_seconds())?.is_empty());
        assert!(messages::get(tx, chat, &id)?.is_none());
        assert!(messages::insert(tx, chat, row)?.is_none());
        Ok(())
    })
}

#[test]
fn a_fast_clocks_change_applies_and_a_later_one_still_wins() -> Result<(), StoreError> {
    let mut store = Store::open(Path::new(":memory:"), &[1; 32])?;
    store.tx(|tx| {
        let chat = "room";
        chats::insert(
            tx,
            &chats::NewChat {
                id: chat,
                mls_group_id: b"room",
                group_id: Some("room@localhost:4181"),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Group,
            },
            1,
        )?;
        let now = 1_000_000;
        // Sent ten minutes ahead: applied, ordered at now + five minutes.
        let fast = (now + 600_000, new_id());
        assert!(apply_received(tx, chat, &[2; 32], Some(60), (fast.0, &fast.1), now)?.is_some());
        assert_eq!(timer::last_at(tx, chat)?, Some(now + MAX_CLOCK_AHEAD_MS));
        // A member with a right clock changes it six minutes later: it wins.
        let later = now + 360_000;
        let id = new_id();
        assert!(apply_received(tx, chat, &[3; 32], Some(3_600), (later, &id), later)?.is_some());
        assert_eq!(
            chats::by_id(tx, chat)?.ok_or(StoreError::Db)?.timer,
            Some(3_600)
        );
        // A change older than both that arrives late does not.
        let id = new_id();
        assert!(apply_received(tx, chat, &[2; 32], Some(60), (now + 1, &id), later)?.is_none());
        Ok(())
    })
}

fn queue_edit_or_reaction(conn: &Connection, chat_id: &str, body: Body) -> Result<(), StoreError> {
    let bytes = Envelope::new(new_id(), 2_000, body)
        .to_bytes()
        .map_err(|_| StoreError::Db)?;
    outbox::queue_message(conn, chat_id, None, &bytes, 2)
}
