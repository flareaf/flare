//! Mailbox lifecycle on a real encrypted store (docs/guidelines/delivery.md
//! D2, D6; docs/guidelines/envelopes.md E4).

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
#[path = "receive_tests/direct_departure.rs"]
mod direct_departure;
#[path = "receive_tests/direct_reach.rs"]
mod direct_reach;
#[path = "receive_tests/group_protocol.rs"]
mod group_protocol;
#[path = "receive_tests/profile_order.rs"]
mod profile_order;

use ed25519_dalek::SigningKey;
use openmls::prelude::MlsGroup;
use rand::random;
use tempfile::TempDir;

use super::*;
use crate::store::{legacy_refs, messages::System};

fn process(session: &mut Session, item: &Item) -> Result<Vec<Event>, Failure> {
    process_item(session, item, None, &mut Effects::default(), None)
}
use crate::content::{Body as Content, Envelope};
use crate::mls::Mls;
use crate::net::CellAddr;
use crate::session::Net;
use crate::store::Store;
use crate::store::chats::NewChat;
use crate::store::messages::State;

const GROUP: &str = "group@cell.test";

fn person(name: &str) -> (Session, TempDir) {
    person_for(name, &SigningKey::from_bytes(&random()))
}

fn person_for(name: &str, identity: &SigningKey) -> (Session, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("core.db"), &random()).unwrap();
    account::insert(store.conn(), name, "cell.test", 1).unwrap();
    let device = SigningKey::from_bytes(&random());
    (
        Session {
            store,
            mls: Mls::new(identity, &device, vec![]).unwrap(),
            net: Arc::new(Net::new(CellAddr::https("cell.test"), device, None).unwrap()),
            identity: identity.verifying_key().to_bytes(),
            reach_key: Some(crate::reach_key::ReachKey::new(identity.as_bytes())),
            request_key: Some(zeroize::Zeroizing::new(identity.to_scalar_bytes())),
            agent: None,
            maintenance: Default::default(),
        },
        dir,
    )
}

fn item(kind: ItemKind, seq: u64, bytes: Vec<u8>) -> Item {
    Item {
        seq,
        kind,
        group_id: Some(GROUP.to_owned()),
        bytes,
    }
}

fn welcome(ana: &Session, ben: &mut Session, group: &mut MlsGroup, seq: u64) -> Item {
    let (bytes, _) = ben.mls.key_package(false).unwrap();
    ben.save(|_| Ok(())).unwrap();
    welcome_for_package(ana, ben, group, seq, &bytes)
}

fn welcome_for_package(
    ana: &Session,
    ben: &Session,
    group: &mut MlsGroup,
    seq: u64,
    bytes: &[u8],
) -> Item {
    let package = ana.mls.claimed_key_package(bytes, &ben.identity).unwrap();
    let commit = ana
        .mls
        .commit(
            group,
            &crate::mls::Change {
                adds: vec![(package, crate::tokens::key_package_ref(bytes, "cell.test"))],
                ..crate::mls::Change::default()
            },
        )
        .unwrap();
    ana.mls.merge(group).unwrap();
    item(ItemKind::Welcome, seq, commit.welcome.unwrap())
}

fn chat(session: &Session) -> chats::Chat {
    chats::by_group(session.store.conn(), GROUP)
        .unwrap()
        .unwrap()
}

fn removal(ana: &Session, ben: &mut Session, group: &mut MlsGroup) -> Vec<Event> {
    let commit = ana.mls.remove_for_test(group, &ben.identity);
    process(ben, &item(ItemKind::Commit, 3, commit)).unwrap()
}

fn timeline(ben: &Session, id: &str) -> Vec<messages::Stored> {
    messages::page(ben.store.conn(), id, None, 10).unwrap().0
}

#[tokio::test]
async fn a_commit_that_removes_me_marks_the_chat_and_fails_its_queue() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let id = chat(&ben).id;
    ben.save(|tx| {
        messages::insert(
            tx,
            &id,
            messages::Message {
                id: "mine".into(),
                mine: true,
                text: "queued".into(),
                at: 2,
                state: State::Sending,
                system: None,
                sender: None,
                reply_to: None,
                forwarded: false,
                edited_at: None,
                edit_event: None,
                retracted: false,
                expires_at: None,
                mentions_me: false,
            },
        )?;
        outbox::queue_message(tx, &id, Some("mine"), b"queued", 2)
    })
    .unwrap();
    let events = removal(&ana, &mut ben, &mut group);
    let chat = chat(&ben);
    assert_eq!(chat.state, ChatState::Removed);
    assert!(
        !ben.mls
            .load_group(&chat.mls_group_id)
            .unwrap()
            .unwrap()
            .is_active()
    );
    assert!(!chats::sending(ben.store.conn(), &id).unwrap());
    let rows = timeline(&ben, &id);
    assert_eq!(rows[0].message.state, State::Failed);
    assert_eq!(rows[1].message.system, Some(System::Removed));
    assert_eq!(cursor(&ben).since, Some(3));
    assert!(
        matches!(&events[..], [Event::MessagesChanged { messages, .. }, Event::ChatsChanged] if messages.len() == 2)
    );
    let core = crate::Core::new(
        crate::Settings {
            data_dir: _b.path().to_owned(),
            cell: CellAddr::https("cell.test"),
            server: "cell.test".to_owned(),
        },
        Arc::new(crate::secrets::MemorySecrets::default()),
        Box::new(|_| {}),
    );
    *core.inner.session.lock().await = Some(ben);
    assert_eq!(
        core.send(&id, "new text".into()).await,
        crate::outcome::Send::Removed
    );
    assert_eq!(
        core.retry(&id, "mine").await,
        crate::outcome::Retry::Removed
    );
}

#[test]
fn readmission_keeps_history_and_read_marker() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let id = chat(&ben).id;
    ben.save(|tx| {
        messages::insert(
            tx,
            &id,
            messages::Message {
                id: "old".into(),
                mine: false,
                text: "history".into(),
                at: 2,
                state: State::Received,
                system: None,
                sender: None,
                reply_to: None,
                forwarded: false,
                edited_at: None,
                edit_event: None,
                retracted: false,
                expires_at: None,
                mentions_me: false,
            },
        )?;
        crate::store::reads::advance(tx, &id)?;
        Ok(())
    })
    .unwrap();
    removal(&ana, &mut ben, &mut group);
    let invalid = item(ItemKind::Welcome, 4, vec![0]);
    assert!(process(&mut ben, &invalid).unwrap().is_empty());
    let previous = chat(&ben);
    assert_eq!(previous.state, ChatState::Removed);
    assert!(
        !ben.mls
            .load_group(&previous.mls_group_id)
            .unwrap()
            .unwrap()
            .is_active()
    );
    let stale = [7_u8; 32];
    ben.save(|tx| legacy_refs::record(tx, &id, &stale, "retired@cell.test"))
        .unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 5);
    process(&mut ben, &invite).unwrap();
    let chat = chat(&ben);
    assert_eq!(chat.id, id);
    assert_eq!(chat.state, ChatState::Active);
    assert!(
        legacy_refs::get(ben.store.conn(), &id, &stale)
            .unwrap()
            .is_none()
    );
    assert_eq!(chat.unread, 0);
    assert_eq!(chat.last.unwrap().text, "history");
    assert!(
        ben.mls
            .load_group(&chat.mls_group_id)
            .unwrap()
            .unwrap()
            .is_active()
    );
    let rows = timeline(&ben, &id);
    assert_eq!(rows[0].message.id, "old");
    assert_eq!(rows[1].message.system, Some(System::Removed));
    assert_eq!(rows[2].message.system, Some(System::Rejoined));
    assert_eq!(outbox::due(ben.store.conn(), 0).unwrap().len(), 1);
}

#[test]
fn a_consumed_welcome_cannot_change_an_active_chat() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let mut invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let id = chat(&ben).id;
    invite.seq = 2;
    assert!(process(&mut ben, &invite).unwrap().is_empty());
    assert_eq!(cursor(&ben).since, Some(2));
    assert_eq!(chat(&ben).id, id);
    assert!(timeline(&ben, &id).is_empty());
}

#[test]
fn welcome_recovers_an_active_row_whose_group_is_missing() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let mut invite = welcome(&ana, &mut ben, &mut group, 1);
    process(&mut ben, &invite).unwrap();
    let original = chat(&ben);
    ben.mls
        .load_group(&original.mls_group_id)
        .unwrap()
        .unwrap()
        .delete(ben.mls.storage())
        .unwrap();
    ben.save(|_| Ok(())).unwrap();
    ana.mls.remove_for_test(&mut group, &ben.identity);
    invite = welcome(&ana, &mut ben, &mut group, 2);
    process(&mut ben, &invite).unwrap();
    let rejoined = chat(&ben);
    assert_eq!(rejoined.id, original.id);
    assert_eq!(rejoined.state, ChatState::Active);
    assert_eq!(
        timeline(&ben, &rejoined.id)[0].message.system,
        Some(System::Rejoined)
    );
}

#[test]
fn reset_marks_only_active_chats_and_clears_the_old_cursor() {
    let (ana, _a) = person("Ana");
    let (mut ben, _b) = person("Ben");
    let mut group = ana.mls.create_group(None, "creator@cell.test").unwrap();
    let invite = welcome(&ana, &mut ben, &mut group, 90);
    process(&mut ben, &invite).unwrap();
    ben.save(|tx| {
        chats::insert(
            tx,
            &NewChat {
                id: "other",
                mls_group_id: b"other",
                group_id: Some("other"),
                peer_identity: None,
                name_from_invite: None,
                kind: ChatKind::Person,
            },
            0,
        )?;
        chats::set_state(tx, "other", ChatState::Removed)
    })
    .unwrap();
    let id = chat(&ben).id;
    let before = cursor(&ben);
    let (after, _) = reset_current(&mut ben, before).unwrap().unwrap();
    assert_eq!(after.since, None);
    assert!(reset_current(&mut ben, before).unwrap().is_none());
    assert_eq!(timeline(&ben, &id)[0].message.system, Some(System::Reset));
    assert!(timeline(&ben, "other").is_empty());
}

fn cursor(ben: &Session) -> MailboxCursor {
    account::mailbox_cursor(ben.store.conn()).unwrap()
}

#[test]
fn restored_sequences_are_accepted_but_obsolete_streams_cannot_rewind_or_ack() {
    for restored in [40, 90] {
        let (mut ben, _b) = person("Ben");
        let request = |seq| item(ItemKind::Request, seq, Vec::new());
        process(&mut ben, &request(90)).unwrap();
        let old = cursor(&ben);
        let (reset, _) = reset_current(&mut ben, old).unwrap().unwrap();
        assert!(matches!(
            apply(&mut ben, reset, &request(restored), None, None).unwrap(),
            Applied::New(..)
        ));
        assert!(matches!(
            apply(&mut ben, reset, &request(restored), None, None).unwrap(),
            Applied::Replay
        ));
        assert!(matches!(
            apply(&mut ben, old, &request(91), None, None).unwrap(),
            Applied::Obsolete
        ));
        assert!(reset_current(&mut ben, old).unwrap().is_none());
        assert!(reset_current(&mut ben, reset).unwrap().is_none());
        assert_eq!(cursor(&ben).since, Some(restored));
    }
}
