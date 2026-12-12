//! Calls reject non-direct conversations and end when the bound device
//! leaves the actual MLS tree (envelopes.md E4; app.md F3/F5).

use super::*;
use flare_core::outcome::{ChatKind, Contacts, CreateGroup, Devices, RemoveDevice};
use support::devices::link_device;
use support::people::chat_named;

#[tokio::test]
async fn a_two_person_group_cannot_mint_for_a_call() {
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let a = make_account(&cell, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let _ = connect(&a, &b).await;
    assert!(a.core.server_info().await.calls());
    let id = eventually("Bob advertises a reach grant", || async {
        let Contacts::Ok { contacts } = a.core.contacts().await else {
            return None;
        };
        contacts
            .into_iter()
            .find(|contact| contact.name.as_deref() == Some("Bob") && contact.reachable)
            .map(|contact| contact.id)
    })
    .await;
    let CreateGroup::Started { chat_id } = a.core.create_group("Test group", &[id], false).await
    else {
        panic!("create a group");
    };
    eventually("Bob joined the two-person group", || async {
        chat_named(&b.core, "Test group")
            .await
            .filter(|chat| chat.kind == ChatKind::Group && chat.people == 2)
    })
    .await;
    assert!(matches!(
        a.core.start_call(&chat_id, false).await,
        StartCall::NotAllowed
    ));
    assert_eq!(provider.hits(), 0);
}

#[tokio::test]
async fn removing_the_winning_device_ends_the_call_not_just_its_sibling() {
    let provider = Stub::start().await;
    let cell = provider.cell().await;
    let a = make_account(&cell, "Alice").await;
    let b = make_account(&cell, "Bob").await;
    let (a_chat, _) = connect(&a, &b).await;
    let sibling = link_device(&cell, &b, "Bob's tablet").await;
    for core in [&a.core, &b.core, &sibling.core] {
        assert!(core.server_info().await.calls());
    }
    let call = dial(&a.core, &a_chat).await;
    send(&a.core, &call, CallStep::Offer, sdp("offer")).await;
    let _ = state(&b.core, &call, CallStateView::RingingIn).await;
    let _ = state(&sibling.core, &call, CallStateView::RingingIn).await;
    assert!(matches!(
        sibling.core.answer_call(&call).await,
        AnswerCall::Ok { .. }
    ));
    send(&sibling.core, &call, CallStep::Answer, sdp("winner")).await;
    let _ = state(&a.core, &call, CallStateView::Connecting).await;
    let (other, _) = state(&b.core, &call, CallStateView::Ended).await;
    assert_eq!(other.reason, Some(EndReason::AnsweredElsewhere));
    assert_eq!(a.core.mark_call(&call, true).await, MarkCall::Ok);
    let changed = Event::CallChanged {
        call_id: call.clone(),
    };
    a.events.lock().unwrap().retain(|event| event != &changed);
    let Devices::Ok { devices } = sibling.core.devices().await else {
        panic!("read own device roster");
    };
    let target = devices
        .into_iter()
        .find(|device| device.this_device)
        .unwrap()
        .device_id;
    eventually("Bob revokes the selected device", || async {
        match b.core.remove_device(&target).await {
            RemoveDevice::Removed => Some(()),
            RemoveDevice::Removing => None,
            _ => panic!("targeted removal must settle"),
        }
    })
    .await;
    eventually(
        "the caller gets a committed membership invalidation",
        || async { a.events.lock().unwrap().contains(&changed).then_some(()) },
    )
    .await;
    let (view, _) = state(&a.core, &call, CallStateView::Ended).await;
    assert_eq!(view.reason, Some(EndReason::Failed));
    assert!(view.ice_servers.is_empty());
    assert!(a.core.active_call().await.is_none());
}
