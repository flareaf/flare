//! Contact cards over real MLS history and a proved directory binding
//! (ARCHITECTURE.md D11; wireframes 3.6 and decision 5; app.md F3, F5).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flare_core::Core;
use flare_core::outcome::{
    Contact, ContactChange, ContactDetails, Contacts, CreateGroup, LookupHandle, MessageState,
    Messages, TakeHandle, Verification,
};
use support::people::{connect, has_message, make_account, send};
use support::{Cell, eventually};
use tokio::time::{Instant, sleep_until};

const SETTLE: Duration = Duration::from_secs(10);

async fn reachable_contact(core: &Core, chat_id: &str) -> Contact {
    eventually("direct chat has a reachable contact", || async {
        let Contacts::Ok { contacts } = core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.chat_id.as_deref() == Some(chat_id) && contact.reachable)
    })
    .await
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn a_contact_shows_handle_and_groups() {
    let cell = Cell::start().await;
    let genesis_settles = Instant::now() + SETTLE;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    let (ana_chat, ben_chat) = connect(&ana, &ben).await;
    let contact = reachable_contact(&ana.core, &ana_chat).await;
    assert_eq!(
        ana.core.contact_details(&contact.id).await,
        ContactDetails::Ok {
            contact: contact.clone(),
            handle: None,
            verified_at: None,
            talked_since: None,
            groups_in_common: vec![],
            moved_handle: None,
        }
    );

    sleep_until(genesis_settles).await;
    assert_eq!(
        ben.core.take_handle("ben").await,
        TakeHandle::Taken {
            handle: "ben".into()
        }
    );
    let binding_settles = Instant::now() + SETTLE;
    let (cy_chat, _) = connect(&ana, &cy).await;
    let cy_contact = reachable_contact(&ana.core, &cy_chat).await;
    send(&ben.core, &ben_chat, "first hello").await;
    has_message(&ana.core, &ana_chat, "first hello", MessageState::Received).await;
    let Messages::Ok { messages, .. } = ana.core.messages(&ana_chat, None, None).await else {
        panic!("read the direct history");
    };
    let first_at = messages
        .iter()
        .find(|message| message.text == "first hello")
        .unwrap()
        .at;
    send(&ana.core, &ana_chat, "later reply").await;
    assert!(matches!(
        ana.core
            .create_group("Launch crew", &[contact.id.clone(), cy_contact.id], false)
            .await,
        CreateGroup::Started { .. }
    ));
    let expected_groups = vec!["Launch crew".to_owned()];
    eventually("Ana and Ben share Launch crew", || async {
        match ana.core.contact_details(&contact.id).await {
            ContactDetails::Ok {
                groups_in_common, ..
            } if groups_in_common == expected_groups => Some(()),
            _ => None,
        }
    })
    .await;

    sleep_until(binding_settles).await;
    let before_lookup = unix_seconds();
    assert_eq!(
        ana.core.lookup_handle("ben").await,
        LookupHandle::Found {
            handle: "ben".into(),
            contact_id: Some(contact.id.clone()),
        }
    );
    let ContactDetails::Ok {
        contact: proved,
        handle,
        verified_at,
        talked_since,
        groups_in_common,
        moved_handle,
    } = ana.core.contact_details(&contact.id).await
    else {
        panic!("read the proved contact");
    };
    assert_eq!(proved.id, contact.id);
    assert_eq!(proved.name.as_deref(), Some("Ben"));
    assert_eq!(proved.verification, Verification::Automatic);
    assert_eq!(handle.as_deref(), Some("ben"));
    assert!(verified_at.is_some_and(|at| (before_lookup..=unix_seconds()).contains(&at)));
    assert_eq!(talked_since, Some(first_at));
    assert_eq!(groups_in_common, expected_groups);
    assert_eq!(moved_handle, None);
}

#[tokio::test]
async fn an_unknown_contact_is_not_found() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    assert_eq!(
        ana.core.contact_details("unknown").await,
        ContactDetails::NotFound
    );
    assert_eq!(
        ana.core.dismiss_key_change("unknown").await,
        ContactChange::NotFound
    );
}
