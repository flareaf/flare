//! Sensitive-room delivery and handle acts on linked devices (keys.md K5–K8;
//! ARCHITECTURE.md D11–D12, §§4–5; wireframes Q6).

use super::fixture::verified_peer;
use super::{Cell, Registered};
use crate::clock::unix_seconds;
use crate::outcome::{
    Composer, CreateGroup, DropHandle, Event, GroupChange, GroupInfoResult, GroupSettings,
    MarkVerified, MessageState, Messages, MyHandle, SafetyNumberResult, Send, TakeHandle,
    Verification,
};
use crate::store::contacts::handles::{Binding, Lookup, by_identity, set_lookup};
use crate::store::{chats, keylog};
use crate::support::devices::link_device;
use crate::support::eventually;
use crate::support::people::{chat_named, connect, make_account};
use crate::support::proxy::Proxy;
use crate::{Core, member_id};

#[tokio::test]
async fn sensitive_group_holds_text_but_delivers_settings_until_old_contact_is_verified() {
    const ROOM: &str = "Sensitive briefing";
    const RENAMED: &str = "Sensitive briefing renamed";
    const TEXT: &str = "Keep this queued until we compare safety numbers again";

    let mut cell = Cell::start().await;
    let wire = Proxy::start(cell.port).await;
    cell.addr.base.clone_from(&wire.base);
    let ana = Registered::original(&cell, "Ana", false).await;
    let ben = Registered::original(&cell, "Ben", false).await;
    let successor = Registered::original(&cell, "Cal", false).await;
    let ben_id = verified_peer(&ana, &ben).await;
    let CreateGroup::Started { chat_id } = ana
        .core
        .create_group(ROOM, std::slice::from_ref(&ben_id), true)
        .await
    else {
        panic!("a compared contact can join a sensitive room");
    };
    drain_to(&ana.core, &ben.core).await;
    let group = ana
        .core
        .with_session(|session| {
            Ok(chats::by_id(session.store.conn(), &chat_id)?
                .unwrap()
                .group_id
                .unwrap())
        })
        .await
        .unwrap();
    let message_route = format!("POST /v1/groups/{group}/messages ");
    let posted = || {
        wire.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.request.starts_with(&message_route))
            .count()
    };
    let before = posted();
    let ben_chat = chat_named(&ben.core, ROOM).await.unwrap().id;
    assert_eq!(composer(&ana.core, &chat_id).await, Composer::Open);
    assert_verification(&ana.core, &ben_id, Verification::Verified).await;

    project_displacement(&ana.core, &ben.identity, &successor.identity).await;
    assert_verification(&ana.core, &ben_id, Verification::Changed).await;
    let held = Composer::HeldForKeyChange {
        contacts: vec![ben_id.clone()],
    };
    assert_eq!(composer(&ana.core, &chat_id).await, held);
    let Send::Queued { message } = ana.core.send(&chat_id, TEXT.into()).await else {
        panic!("the held text should remain a queued local message");
    };
    drain_to(&ana.core, &ben.core).await;
    assert_text_state(
        &ana.core,
        &chat_id,
        &message.id,
        TEXT,
        MessageState::Sending,
    )
    .await;
    assert_eq!(posted(), before, "held text did not leave the sender");
    assert_no_text(&ben.core, &ben_chat, &message.id, TEXT).await;

    assert_eq!(
        ana.core
            .set_group_settings(
                &chat_id,
                GroupSettings {
                    name: Some(RENAMED.to_owned()),
                    ..GroupSettings::default()
                },
            )
            .await,
        GroupChange::Done
    );
    drain_to(&ana.core, &ben.core).await;
    let GroupInfoResult::Ok { info } = ben.core.group_info(&ben_chat).await else {
        panic!("Ben still has the sensitive room");
    };
    assert_eq!(info.name, RENAMED);
    assert!(
        info.sensitive,
        "the settings commit did not lift sensitivity"
    );
    assert_eq!(posted(), before, "settings did not send the held text");
    assert_eq!(composer(&ana.core, &chat_id).await, held);
    assert_no_text(&ben.core, &ben_chat, &message.id, TEXT).await;

    let scan = ben
        .core
        .safety_payload(&member_id(&ana.identity))
        .await
        .unwrap();
    assert_eq!(
        ana.core.mark_verified(&ben_id, Some(&scan)).await,
        MarkVerified::Verified
    );
    assert_verification(&ana.core, &ben_id, Verification::Verified).await;
    assert_eq!(composer(&ana.core, &chat_id).await, Composer::Open);
    drain_to(&ana.core, &ben.core).await;
    // The cell may see another envelope or retry. It must deliver this
    // exact queued message once, rather than one HTTP attempt in total.
    assert_text_state(&ana.core, &chat_id, &message.id, TEXT, MessageState::Sent).await;
    assert_text_state(
        &ben.core,
        &ben_chat,
        &message.id,
        TEXT,
        MessageState::Received,
    )
    .await;
}

#[tokio::test]
async fn own_handle_acts_follow_real_link_admission() {
    const HANDLE: &str = "ana_laptop";
    let cell = Cell::start().await;
    let phone = make_account(&cell, "Ana").await;
    // A new cell's VRF genesis leaf must settle before Core can pin it.
    let public = crate::net::Client::new(cell.addr.clone()).unwrap();
    eventually("the local directory settles its genesis leaf", || async {
        public.key_log_head(1).await.ok()
    })
    .await;
    assert_eq!(
        phone.core.take_handle(HANDLE).await,
        TakeHandle::Taken {
            handle: HANDLE.to_owned(),
        }
    );
    let snapshot = phone
        .core
        .with_session(|session| Ok(keylog::handle_state(session.store.conn())?))
        .await
        .unwrap();
    assert_eq!(snapshot.acts.len(), 1);
    let laptop = link_device(&cell, &phone, "Laptop").await;
    eventually(
        "the laptop has the phone's handle act and watch",
        || async {
            let received = laptop
                .core
                .with_session(|session| Ok(keylog::handle_state(session.store.conn())?))
                .await
                .unwrap();
            (received == snapshot).then_some(())
        },
    )
    .await;
    assert_eq!(
        laptop.core.handle().await,
        MyHandle::Held {
            handle: HANDLE.to_owned(),
        }
    );
    assert_eq!(laptop.core.drop_handle().await, DropHandle::Dropped);
    eventually(
        "freeing the handle on the laptop updates the phone",
        || async { (phone.core.handle().await == MyHandle::None).then_some(()) },
    )
    .await;

    let ben = make_account(&cell, "Ben").await;
    let carol = make_account(&cell, "Carol").await;
    connect(&phone, &ben).await;
    let ben_key = ben
        .core
        .with_session(|session| Ok(session.identity))
        .await
        .unwrap();
    let ben_id = member_id(&ben_key);
    let successor = carol
        .core
        .with_session(|session| Ok(session.identity))
        .await
        .unwrap();
    project_displacement(&phone.core, &ben_key, &successor).await;
    phone.core.flush().await.unwrap();
    eventually("the laptop reports the changed contact's key", || async {
        laptop
            .events
            .lock()
            .unwrap()
            .contains(&Event::KeyChanged {
                contact_id: ben_id.clone(),
            })
            .then_some(())
    })
    .await;
    assert_verification(&laptop.core, &ben_id, Verification::Changed).await;
}

// Inject only the projection of the already-verified directory evidence. The
// exact same-slot binding must exist first or the store rejects displacement.
async fn project_displacement(core: &Core, old: &[u8; 32], successor: &[u8; 32]) {
    const HANDLE: &str = "ben";
    let prior_binding = Binding {
        slot: [7; 32],
        index: 2,
    };
    core.with_session(|session| {
        session.save(|tx| {
            let contact = by_identity(tx, old)?.unwrap();
            let now = unix_seconds();
            assert!(set_lookup(
                tx,
                &contact,
                HANDLE,
                now,
                Lookup::Same(prior_binding)
            )?);
            let anchored = by_identity(tx, old)?.unwrap();
            assert_eq!(anchored.handle.as_deref(), Some(HANDLE));
            assert_eq!(anchored.binding, Some(prior_binding));
            assert!(set_lookup(
                tx,
                &anchored,
                HANDLE,
                now,
                Lookup::Moved {
                    key: *successor,
                    binding: Binding {
                        index: 3,
                        ..prior_binding
                    }
                }
            )?);
            crate::own::contact_changed(tx, old)?;
            Ok(())
        })
    })
    .await
    .unwrap();
}

async fn drain_to(sender: &Core, recipient: &Core) {
    sender.flush().await.unwrap();
    recipient.drain().await.unwrap();
}

async fn composer(core: &Core, chat: &str) -> Composer {
    let Messages::Ok { chat, .. } = core.messages(chat, None, None).await else {
        panic!("local room history");
    };
    chat.composer
}

async fn assert_verification(core: &Core, contact: &str, expected: Verification) {
    let SafetyNumberResult::Ok { safety } = core.safety_number(contact).await else {
        panic!("safety number for the original contact");
    };
    assert_eq!(safety.verification, expected);
}

async fn assert_no_text(core: &Core, chat: &str, id: &str, text: &str) {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("local room history");
    };
    assert!(
        messages
            .iter()
            .all(|message| message.id != id && message.text != text),
        "held human text leaked to the recipient"
    );
}

async fn assert_text_state(core: &Core, chat: &str, id: &str, text: &str, state: MessageState) {
    let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
        panic!("local room history");
    };
    let mut copies = messages
        .iter()
        .filter(|message| message.id == id || message.text == text);
    let Some(message) = copies.next() else {
        panic!("the original queued message");
    };
    assert!(copies.next().is_none(), "the queued text arrived twice");
    assert_eq!(message.id, id);
    assert_eq!(message.text, text);
    assert_eq!(message.state, state);
}
