//! Handle ownership and contact proofs through real Core and a disposable
//! cell (ARCHITECTURE.md D3, D11; docs/guidelines/keys.md K5–K7).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use flare_core::Core;
use flare_core::outcome::{
    Contact, Contacts, DropHandle, Event, LookupHandle, MyHandle, TakeHandle, Verification,
};
use support::people::{connect, create_account, make_account};
use support::{Cell, Device, eventually};
use tokio::time::{Instant, sleep_until};

// The external cell has a wall clock. Wait from after each acknowledged
// append, so its next head is eligible to cover that leaf (K6).
const SETTLE: Duration = Duration::from_secs(10);
const HANDLE: &str = "alice_7";

async fn contact_for_chat(core: &Core, chat_id: &str) -> Option<Contact> {
    let Contacts::Ok { contacts } = core.contacts().await else {
        panic!("the contact list must be readable");
    };
    contacts
        .into_iter()
        .find(|contact| contact.chat_id.as_deref() == Some(chat_id))
}

#[tokio::test(flavor = "multi_thread")]
async fn settled_handle_proof_upgrades_the_contact_and_a_tombstone_retires_it() {
    let cell = Cell::start_with(&[
        ("FLARE_SERVER", ""),
        ("FLARE_DIRECTORY", ""),
        ("FLARE_PEERS", ""),
        ("FLARE_VRF_KEY", ""),
        ("FLARE_METRICS_DIR", ""),
        ("FLARE_APNS_KEY", ""),
        ("FLARE_APNS_KEY_ID", ""),
        ("FLARE_APNS_TEAM_ID", ""),
        ("FLARE_APNS_TOPIC", ""),
        ("FLARE_FCM_SERVICE_ACCOUNT", ""),
        ("FLARE_TURN_KEY_ID", ""),
        ("FLARE_TURN_API_TOKEN", ""),
    ])
    .await;
    let genesis_settles = Instant::now() + SETTLE;
    let observer_install = Device::new(&cell.addr);
    let observer = observer_install.start();
    let owner = make_account(&cell, "Alice").await;
    create_account(&observer.core, "Bob").await;
    assert_eq!(owner.core.handle().await, MyHandle::None);
    assert_eq!(observer.core.handle().await, MyHandle::None);
    assert_eq!(
        observer.core.take_handle("@alice/7").await,
        TakeHandle::Invalid
    );
    assert_eq!(
        observer.core.lookup_handle("@@alice_7").await,
        LookupHandle::Invalid
    );

    sleep_until(genesis_settles).await;
    let TakeHandle::Taken { handle } = owner.core.take_handle("  @ALICE_7  ").await else {
        panic!("Alice must take the normalized handle");
    };
    let binding_settles = Instant::now() + SETTLE;
    assert_eq!(handle, HANDLE);
    assert_eq!(
        owner.core.handle().await,
        MyHandle::Held {
            handle: handle.clone()
        }
    );
    assert_eq!(
        observer.core.take_handle("@Alice_7").await,
        TakeHandle::Unavailable
    );
    assert_eq!(observer.core.handle().await, MyHandle::None);

    sleep_until(binding_settles).await;
    assert_eq!(
        observer.core.lookup_handle(" @Alice_7 ").await,
        LookupHandle::Found {
            handle: handle.clone(),
            contact_id: None
        }
    );
    assert_eq!(
        observer.core.lookup_handle("alice_8").await,
        LookupHandle::NotFound
    );
    let (chat_id, _) = connect(&observer, &owner).await;
    let alice = eventually("Alice is in Bob's contact list", || {
        contact_for_chat(&observer.core, &chat_id)
    })
    .await;
    assert_eq!(alice.name.as_deref(), Some("Alice"));
    assert_eq!(alice.verification, Verification::Unverified);
    assert_eq!(alice.handle, None);

    assert_eq!(
        observer.core.lookup_handle(&handle).await,
        LookupHandle::Found {
            handle: handle.clone(),
            contact_id: Some(alice.id.clone())
        }
    );
    let proved = contact_for_chat(&observer.core, &chat_id).await.unwrap();
    assert_eq!(proved.id, alice.id);
    assert_eq!(proved.handle.as_deref(), Some(handle.as_str()));
    assert_eq!(proved.verification, Verification::Automatic);

    // Keep Bob's proved binding but turn off his scanner. An unsigned 404
    // alone must not cause any downgrade, even when the server has freed it.
    drop(observer);
    assert_eq!(owner.core.drop_handle().await, DropHandle::Dropped);
    let tombstone_settles = Instant::now() + SETTLE;
    assert_eq!(owner.core.handle().await, MyHandle::None);
    assert_eq!(owner.core.drop_handle().await, DropHandle::NoHandle);
    sleep_until(tombstone_settles).await;

    let (offline_scanner, _) = observer_install.open();
    assert_eq!(
        offline_scanner.lookup_handle(&handle).await,
        LookupHandle::NotFound
    );
    let still_proved = contact_for_chat(&offline_scanner, &chat_id).await.unwrap();
    assert_eq!(still_proved.id, alice.id);
    assert_eq!(still_proved.verification, Verification::Automatic);
    drop(offline_scanner);

    // Starting the app scans the signed head and its new leaves. Keep the
    // original MLS identity and chat, but stop showing the old proof as valid.
    let observer = observer_install.start();
    let reconciled = eventually("Bob reconciles the settled tombstone", || async {
        let contact = contact_for_chat(&observer.core, &chat_id).await?;
        let refreshed = observer
            .events
            .lock()
            .unwrap()
            .contains(&Event::ChatsChanged);
        (contact.verification == Verification::Unverified && refreshed).then_some(contact)
    })
    .await;
    assert_eq!(reconciled.id, alice.id);
    assert_eq!(reconciled.name, alice.name);
    assert_eq!(reconciled.moved_handle, None);
    assert!(
        !observer
            .events
            .lock()
            .unwrap()
            .contains(&Event::KeyChanged {
                contact_id: alice.id
            })
    );
}
