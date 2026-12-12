//! Report refusal preserves the requested block (decision 37; F2–F4, E3).

#![allow(clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{ContactResult, Contacts, MessageState, Messages, Report};
use percent_encoding::percent_decode_str;
use support::people::{connect, has_message, make_account, send};
use support::{Cell, eventually};

#[tokio::test]
async fn unsupported_mail_target_does_not_undo_the_exact_contact_block() {
    // The default disposable cell identifies its server as localhost:<port>.
    let cell = Cell::start().await;
    let ann = make_account(&cell, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    let cara = make_account(&cell, "Cara").await;
    connect(&ann, &ben).await;
    connect(&ann, &cara).await;

    let Contacts::Ok { contacts } = ann.core.contacts().await else {
        panic!("list contacts");
    };
    let Some(ben) = contacts
        .iter()
        .find(|contact| contact.name.as_deref() == Some("Ben"))
    else {
        panic!("Ben is in contacts");
    };
    let Some(cara) = contacts
        .iter()
        .find(|contact| contact.name.as_deref() == Some("Cara"))
    else {
        panic!("Cara is in contacts");
    };
    assert!(matches!(
        ann.core.report("not-a-contact", &[]).await,
        Report::NotFound
    ));
    assert!(matches!(
        ann.core.report(&ben.id, &[]).await,
        Report::UnsupportedTarget
    ));
    assert!(matches!(
        ann.core.contact(&ben.id).await,
        ContactResult::Ok { contact } if contact.blocked
    ));
    assert!(matches!(
        ann.core.contact(&cara.id).await,
        ContactResult::Ok { contact } if !contact.blocked
    ));
}

#[tokio::test]
async fn the_native_draft_uses_only_selected_peer_text_after_blocking() {
    let cell = Cell::start_with(&[("FLARE_SERVER", "example.com")]).await;
    let ann = make_account(&cell, "Ann").await;
    let ben = make_account(&cell, "Ben").await;
    let cara = make_account(&cell, "Cara").await;
    let (chat, ben_chat) = connect(&ann, &ben).await;
    let (other, cara_chat) = connect(&ann, &cara).await;

    let chosen = "Selected transcript";
    let untouched = "Another message from the same contact";
    let foreign = "A different conversation";
    send(&ben.core, &ben_chat, chosen).await;
    send(&ben.core, &ben_chat, untouched).await;
    send(&cara.core, &cara_chat, foreign).await;
    has_message(&ann.core, &chat, untouched, MessageState::Received).await;
    let chosen_id = message_id(&ann.core, &chat, chosen).await;
    let foreign_id = message_id(&ann.core, &other, foreign).await;
    let Contacts::Ok { contacts } = ann.core.contacts().await else {
        panic!("list contacts");
    };
    let Some(ben) = contacts
        .iter()
        .find(|contact| contact.name.as_deref() == Some("Ben"))
    else {
        panic!("Ben is in contacts");
    };

    let Report::Ready(draft) = ann
        .core
        .report(&ben.id, &[foreign_id, chosen_id.clone(), chosen_id])
        .await
    else {
        panic!("draft the report after blocking");
    };
    assert_eq!(draft.address(), "abuse@example.com");
    let Some((_, encoded)) = draft.url().split_once("&body=") else {
        panic!("draft body");
    };
    let body = percent_decode_str(encoded).decode_utf8_lossy();
    assert_eq!(body.matches(chosen).count(), 1);
    assert!(!body.contains(untouched));
    assert!(!body.contains(foreign));
    assert!(matches!(
        ann.core.contact(&ben.id).await,
        ContactResult::Ok { contact } if contact.blocked
    ));
}

async fn message_id(core: &Core, chat: &str, text: &str) -> String {
    eventually("incoming evidence arrives", || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages
            .into_iter()
            .find(|message| message.text == text)
            .map(|message| message.id)
    })
    .await
}
