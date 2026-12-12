//! Projection edge cases: no synthetic Welcome history, clean received
//! names, explained refusals (docs/guidelines/text.md T1, app.md F3).

#![allow(clippy::unwrap_used)]

use super::*;
use crate::mls::Mls;
use crate::store::{Store, chats};
use crate::tokens::key_package_ref;
use ed25519_dalek::SigningKey;

fn store(dir: &tempfile::TempDir, kind: ChatKind, group: &[u8], peer: Option<&[u8]>) -> Store {
    let mut store = Store::open(&dir.path().join("flare.db"), &[44; 32]).unwrap();
    store
        .tx(|tx| {
            chats::insert(
                tx,
                &chats::NewChat {
                    id: "chat",
                    mls_group_id: group,
                    group_id: Some("delivery@cell"),
                    peer_identity: peer,
                    name_from_invite: None,
                    kind,
                },
                1,
            )
        })
        .unwrap();
    store
}

#[test]
fn reach_counts_only_in_a_person_chat() {
    for (kind, allowed) in [
        (ChatKind::Person, true),
        (ChatKind::Group, false),
        (ChatKind::Agent, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let peer = [1; 32];
        let store = store(&dir, kind, b"group", Some(&peer));
        let chat = chats::by_id(store.conn(), "chat").unwrap().unwrap();
        assert_eq!(reach_counts(&chat, &peer), allowed);
        assert!(!reach_counts(&chat, &[2; 32]));
    }
}

#[test]
fn failed_line_names_policy_and_refusals() {
    let add = CommitIntent::Add {
        key_packages: vec![],
    };
    assert_eq!(
        failed_line(CommitFailure::Policy, &add),
        Some(System::ChangeNotAllowed {
            change: ChangeKind::Add
        })
    );
    for code in ["group_full", "key_package_ref"] {
        assert_eq!(
            failed_line(CommitFailure::Refused(code), &add),
            Some(System::Refused {
                code: code.to_owned(),
                change: ChangeKind::Add,
            })
        );
    }
    assert_eq!(
        failed_line(CommitFailure::Policy, &CommitIntent::Update),
        None
    );
}

fn person(id: u8) -> Member {
    Member {
        identity: [id; 32],
        name: None,
        kind: MemberKind::Person,
        admin: false,
    }
}

#[test]
fn members_diff_names_who_came_and_went() {
    let lines = diff(
        &[person(1), person(2), person(3)],
        &[person(1), person(4)],
        [1; 32],
        &[[2; 32]],
    );
    assert_eq!(
        lines,
        [
            System::MemberAdded {
                by: [1; 32],
                members: vec![[4; 32]]
            },
            System::MemberLeft { member: [2; 32] },
            System::MemberRemoved {
                by: [1; 32],
                members: vec![[3; 32]]
            },
        ]
    );
}

fn projected_name(name: &str) -> (Option<String>, Vec<Event>, usize) {
    let secret = SigningKey::from_bytes(&[1; 32]);
    let device = SigningKey::from_bytes(&[2; 32]);
    let me = secret.verifying_key().to_bytes();
    let mls = Mls::new(&secret, &device, Vec::new()).unwrap();
    let state = GroupState::new(name, &me, 2);
    let group = mls
        .create_group(Some(&state), &key_package_ref(&[3; 32], "cell"))
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut store = store(&dir, ChatKind::Group, group.group_id().as_slice(), None);
    let chat = chats::by_id(store.conn(), "chat").unwrap().unwrap();
    let events = store
        .tx(|tx| refresh(tx, &me, &chat, &group, None, &[], None))
        .unwrap();
    let chat = chats::by_id(store.conn(), "chat").unwrap().unwrap();
    let (messages, _) = messages::page(store.conn(), "chat", None, 5).unwrap();
    (chat.name, events, messages.len())
}

#[test]
fn a_welcome_refresh_writes_no_lines() {
    let (name, events, lines) = projected_name("Crew");
    assert_eq!(name.as_deref(), Some("Crew"));
    assert_eq!(
        events,
        [
            Event::MembersChanged {
                chat_id: "chat".to_owned()
            },
            Event::ChatsChanged
        ]
    );
    assert_eq!(lines, 0);
}

#[test]
fn a_received_name_is_cleaned() {
    assert_eq!(
        projected_name("  New\u{2066} \t name\n ").0.as_deref(),
        Some("New name")
    );
    assert_eq!(projected_name("  \u{2066} \t \n ").0, None);
}
