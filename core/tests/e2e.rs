//! core against a real cell: two people make accounts, meet by invite and
//! talk, a restart keeps everything, a reset invite stops working, and a
//! registration whose answer was lost gets the same device after a restart
//! (spec use case 1; docs/guidelines/app.md F3, F5; docs/guidelines/keys.md
//! K1, K2, K11; roadmap task 07b). Helpers in support/people.rs (task 01).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::outcome::{Accept, AccountState, CodeKind, CreateKeys, MessageState, Publish};
use support::people::{create_account, has_message, invite_link, only_chat, send};
use support::proxy::{BlobFault, Proxy};
use support::{Cell, Device, eventually};

#[tokio::test(flavor = "multi_thread")]
async fn two_people_meet_by_invite_and_talk_through_a_cell() {
    let cell = Cell::start().await;
    let ana_device = Device::new(&cell.addr);
    let ben_device = Device::new(&cell.addr);
    let ana = ana_device.start();
    let ben = ben_device.start();
    create_account(&ana.core, "Ana").await;
    create_account(&ben.core, "Ben").await;

    // Ben's invite is named before anything happens, and is his own to him.
    let link = invite_link(&ben.core, false).await;
    assert_eq!(
        invite_link(&ben.core, false).await,
        link,
        "the same until reset"
    );
    assert_eq!(
        ana.core.inspect(&link).await,
        CodeKind::Contact {
            name: Some("Ben".to_owned())
        }
    );
    assert_eq!(ben.core.inspect(&link).await, CodeKind::Own);
    assert_eq!(ben.core.accept(&link).await, Accept::Own);

    let Accept::Started { chat_id } = ana.core.accept(&link).await else {
        panic!("Ana starts a chat");
    };
    // Each learns the other's name from inside the chat.
    let ben_chat = eventually("Ben has a chat with Ana", || async {
        only_chat(&ben.core)
            .await
            .filter(|chat| chat.name.as_deref() == Some("Ana"))
    })
    .await;
    eventually("Ana sees Ben's name", || async {
        only_chat(&ana.core)
            .await
            .filter(|chat| chat.name.as_deref() == Some("Ben") && chat.id == chat_id)
    })
    .await;

    send(&ana.core, &chat_id, "hello Ben").await;
    has_message(&ben.core, &ben_chat.id, "hello Ben", MessageState::Received).await;
    has_message(&ana.core, &chat_id, "hello Ben", MessageState::Sent).await;
    send(&ben.core, &ben_chat.id, "hi Ana").await;
    has_message(&ana.core, &chat_id, "hi Ana", MessageState::Received).await;

    // A restart keeps the account, the chat and the group's keys.
    ana.stop().await;
    let ana = ana_device.start();
    assert!(matches!(
        ana.core.account().await,
        AccountState::Ready { .. }
    ));
    send(&ana.core, &chat_id, "back again").await;
    has_message(
        &ben.core,
        &ben_chat.id,
        "back again",
        MessageState::Received,
    )
    .await;
    send(&ben.core, &ben_chat.id, "welcome back").await;
    has_message(&ana.core, &chat_id, "welcome back", MessageState::Received).await;

    // The same invite again finds the chat; a reset invite stops working.
    assert_eq!(
        ana.core.accept(&link).await,
        Accept::Existing {
            chat_id: chat_id.clone()
        }
    );
    let new_link = invite_link(&ben.core, true).await;
    assert_ne!(new_link, link);
    let cy_device = Device::new(&cell.addr);
    let cy = cy_device.start();
    create_account(&cy.core, "Cy").await;
    assert_eq!(cy.core.accept(&link).await, Accept::Spent);
    assert!(matches!(
        cy.core.accept(&new_link).await,
        Accept::Started { .. }
    ));
    assert_eq!(
        cy.core.accept("https://flareaf.com/l#somewhere").await,
        Accept::Invalid
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_registration_answer_gets_the_same_device_after_a_restart() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let device = Device::new(&addr);

    let (core, _) = device.open();
    assert_eq!(core.create_keys("Dee").await, CreateKeys::Created);
    let keys = device.secrets.get_item();
    *proxy.lose.lock().unwrap() = Some("POST /v1/accounts".to_owned());
    assert_eq!(core.publish().await, Publish::Unreachable);
    let first = proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .find(|seen| seen.request.starts_with("POST /v1/accounts"))
        .cloned()
        .unwrap();
    assert!(first.lost && first.status.contains(" 201 "), "{first:?}");
    let device_id = device_id_in(&first.body);
    drop(core);

    // The app starts again: the keys are kept, the account not yet confirmed.
    let (core, _) = device.open();
    assert_eq!(
        core.account().await,
        AccountState::Unpublished {
            name: "Dee".to_owned(),
            server: "test.server".to_owned(),
        }
    );
    // A device made here is no linked device: resuming a link leaves it.
    assert_eq!(core.resume_link().await, None);
    assert!(matches!(core.publish().await, Publish::Ready { .. }));
    let again = proxy
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| seen.request.starts_with("POST /v1/accounts"))
        .nth(1)
        .cloned()
        .unwrap();
    assert!(!again.lost && again.status.contains(" 200 "), "{again:?}");
    assert_eq!(device_id_in(&again.body), device_id, "the same device");
    assert_eq!(device.secrets.get_item(), keys, "no second identity");
    assert!(matches!(core.account().await, AccountState::Ready { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_ordinary_account_is_no_link_to_resume() {
    let cell = Cell::start().await;
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base.clone_from(&proxy.base);
    let device = Device::new(&addr);
    let (core, _) = device.open();
    assert_eq!(core.create_keys("Dee").await, CreateKeys::Created);
    proxy.fault(
        "POST /v1/accounts",
        BlobFault::Refuse {
            status: 429,
            code: "rate_limited",
            retry_after: Some(60),
            after_forward: false,
        },
    );
    assert_eq!(core.publish().await, Publish::RateLimited);
    // The publication is held back, but this account was never linked.
    assert_eq!(core.resume_link().await, None);
}

/// The `device_id` of a registration's JSON answer.
fn device_id_in(body: &str) -> String {
    let json_start = body.find('{').unwrap();
    let value: serde_json::Value = serde_json::from_str(body[json_start..].trim()).unwrap();
    value["device_id"].as_str().unwrap().to_owned()
}

trait Item {
    fn get_item(&self) -> Vec<u8>;
}

impl Item for flare_core::secrets::MemorySecrets {
    fn get_item(&self) -> Vec<u8> {
        use flare_core::secrets::SecretStore;
        self.get("account").unwrap().unwrap()
    }
}
