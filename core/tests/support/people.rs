//! People for core's end-to-end tests: an account made and published on a
//! real cell, two accounts met by invite, and the waits on chats and messages
//! every test repeats (docs/guidelines/app.md F3, F5;
//! docs/guidelines/keys.md K1, K2; roadmap task 01).

use flare_core::Core;
use flare_core::outcome::{
    Accept, AccountState, ChatSummary, Chats, CreateKeys, InviteResult, MessageState, Messages,
    Publish, Send,
};

use super::{Cell, Device, Running, eventually};

pub async fn create_account(core: &Core, name: &str) {
    assert_eq!(core.account().await, AccountState::None);
    assert_eq!(core.create_keys(name).await, CreateKeys::Created);
    assert_eq!(
        core.account().await,
        AccountState::Unpublished {
            name: name.to_owned(),
            server: "test.server".to_owned(),
        }
    );
    let me = match core.publish().await {
        Publish::Ready { me } => me,
        other => panic!("{name} publishes: {other:?}"),
    };
    assert_eq!(me.name, name);
}

pub async fn make_account(cell: &Cell, name: &str) -> Running {
    let device = Device::new(&cell.addr);
    let mut running = device.start();
    create_account(&running.core, name).await;
    running.device = Some(device);
    running
}

pub async fn invite_link(core: &Core, reset: bool) -> String {
    match core.invite(reset).await {
        InviteResult::Ok { invite } => invite.link,
        other => panic!("an invite: {other:?}"),
    }
}

pub async fn only_chat(core: &Core) -> Option<ChatSummary> {
    match core.chats().await {
        Chats::Ok { chats } if chats.len() == 1 => chats.into_iter().next(),
        _ => None,
    }
}

pub async fn chat_named(core: &Core, name: &str) -> Option<ChatSummary> {
    match core.chats().await {
        Chats::Ok { chats } => chats
            .into_iter()
            .find(|chat| chat.name.as_deref() == Some(name)),
        _ => None,
    }
}

/// Waits until `text` is in the chat with `state`.
pub async fn has_message(core: &Core, chat_id: &str, text: &str, state: MessageState) {
    eventually(&format!("{text:?} is {state:?}"), || async {
        match core.messages(chat_id, None, None).await {
            Messages::Ok { messages, .. } => messages
                .iter()
                .any(|message| message.text == text && message.state == state)
                .then_some(()),
            _ => None,
        }
    })
    .await;
}

pub async fn send(core: &Core, chat_id: &str, text: &str) {
    assert!(
        matches!(core.send(chat_id, text.into()).await, Send::Queued { .. }),
        "{text:?} is queued"
    );
}

/// `b`'s invite, accepted by `a`; waits until each has a chat named after
/// the other. Gives (a's chat id, b's chat id).
pub async fn connect(a: &Running, b: &Running) -> (String, String) {
    let name = |state: AccountState| match state {
        AccountState::Ready { me } => me.name,
        other => panic!("a published account: {other:?}"),
    };
    let (a_name, b_name) = (name(a.core.account().await), name(b.core.account().await));
    let link = invite_link(&b.core, false).await;
    let chat_id = match a.core.accept(&link).await {
        Accept::Started { chat_id } => chat_id,
        other => panic!("{a_name} starts a chat with {b_name}: {other:?}"),
    };
    let b_chat = eventually(&format!("{b_name} has a chat with {a_name}"), || async {
        chat_named(&b.core, &a_name).await
    })
    .await;
    eventually(&format!("{a_name} sees {b_name}'s name"), || async {
        chat_named(&a.core, &b_name)
            .await
            .filter(|chat| chat.id == chat_id)
    })
    .await;
    (chat_id, b_chat.id)
}
