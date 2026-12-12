//! Edit and delete for everyone through a real cell and linked devices
//! (roadmap Q2; DESIGN.md V7; docs/guidelines/delivery.md D4).

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use flare_core::outcome::{Edit, Message, MessageState, Messages, React, Retract, Send};
use flare_core::{Core, Draft};
use support::devices::link_device;
use support::people::{chat_named, connect, make_account};
use support::{Cell, Running, eventually};

struct Conversation {
    ana: Running,
    ben: Running,
    laptop: Running,
    ana_chat: String,
    ben_chat: String,
    laptop_chat: String,
    _cell: Cell,
}

impl Conversation {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let ana = make_account(&cell, "Ana").await;
        let ben = make_account(&cell, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        let laptop = link_device(&cell, &ana, "Laptop").await;
        let laptop_chat = eventually("Laptop shows the Ben conversation", || {
            chat_named(&laptop.core, "Ben")
        })
        .await
        .id;
        Self {
            ana,
            ben,
            laptop,
            ana_chat,
            ben_chat,
            laptop_chat,
            _cell: cell,
        }
    }

    fn readers(&self) -> [(&Core, &str, MessageState); 3] {
        [
            (&self.ana.core, &self.ana_chat, MessageState::Sent),
            (&self.ben.core, &self.ben_chat, MessageState::Received),
            (&self.laptop.core, &self.laptop_chat, MessageState::Sent),
        ]
    }

    async fn send_original(&self, text: &str) -> String {
        let target = send(&self.ana.core, &self.ana_chat, text, None).await;
        for (core, chat, state) in self.readers() {
            wait_for(core, chat, &target, "the original is delivered", |row| {
                row.state == state && row.text == text
            })
            .await;
        }
        target
    }

    async fn quote(&self, target: &str, original: &str) -> String {
        let reply = send(&self.ben.core, &self.ben_chat, "My reply", Some(target)).await;
        for (core, chat, _) in self.readers() {
            let row = wait_for(core, chat, &reply, "the reply is delivered", |_| true).await;
            let preview = row.reply_to.expect("reply has a quote");
            assert_eq!(preview.id, target);
            assert_eq!(preview.text.as_deref(), Some(original));
            assert!(!preview.retracted);
        }
        reply
    }
}

async fn send(core: &Core, chat: &str, text: &str, reply_to: Option<&str>) -> String {
    match core
        .send(
            chat,
            Draft {
                text: text.to_owned(),
                reply_to: reply_to.map(str::to_owned),
                ..Draft::default()
            },
        )
        .await
    {
        Send::Queued { message } => message.id,
        other => panic!("could not send {text:?}: {other:?}"),
    }
}

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("could not read {chat}: {other:?}"),
    }
}

async fn wait_for(
    core: &Core,
    chat: &str,
    id: &str,
    what: &str,
    matches: impl Fn(&Message) -> bool + Copy,
) -> Message {
    eventually(&format!("{what} ({id} in {chat})"), || async {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|row| row.id == id && matches(row))
    })
    .await
}

#[tokio::test]
async fn an_edit_reaches_the_other_side_and_my_other_device() {
    let chat = Conversation::start().await;
    let original = "Meet at the station";
    let target = chat.send_original(original).await;
    let reply = chat.quote(&target, original).await;

    for text in ["Meet at the library", "Meet at the park"] {
        let Edit::Ok { message } = chat.ana.core.edit(&chat.ana_chat, &target, text).await else {
            panic!("Ana edits her delivered text to {text:?}");
        };
        assert_eq!(message.id, target);
        assert_eq!(message.text, text);
        assert!(message.edited);
        for (core, id, state) in chat.readers() {
            let row = wait_for(core, id, &target, "the revised text is delivered", |row| {
                row.edited && row.text == text
            })
            .await;
            assert_eq!(row.state, state);
            assert!(!row.retracted);
            let page = timeline(core, id).await;
            assert_eq!(page.iter().filter(|row| row.id == target).count(), 1);
            assert!(page.iter().all(|row| row.text != original));
            let preview = page
                .iter()
                .find(|row| row.id == reply)
                .and_then(|row| row.reply_to.as_ref())
                .expect("the existing reply still quotes its target");
            assert_eq!(preview.id, target);
            assert_eq!(preview.text.as_deref(), Some(text));
            assert!(!preview.retracted);
        }
    }
}

#[tokio::test]
async fn a_retract_empties_the_text_and_drops_reactions() {
    let chat = Conversation::start().await;
    let original = "Do not keep this text";
    let target = chat.send_original(original).await;
    let reply = chat.quote(&target, original).await;
    let reaction = chat
        .ben
        .core
        .react(&chat.ben_chat, &target, Some("👍"))
        .await;
    assert!(matches!(reaction, React::Ok { .. }), "{reaction:?}");
    for (core, id, _) in chat.readers() {
        wait_for(core, id, &target, "Ben's reaction is delivered", |row| {
            row.reactions.iter().any(|reaction| reaction.emoji == "👍")
        })
        .await;
    }

    let mixed = chat
        .ana
        .core
        .retract(&chat.ana_chat, &[target.clone(), reply.clone()])
        .await;
    assert!(matches!(mixed, Retract::NotFound), "{mixed:?}");
    // A later send crosses the same mailboxes before we check the rejection.
    let fence = send(&chat.ana.core, &chat.ana_chat, "Checking in", None).await;
    for (core, id, state) in chat.readers() {
        wait_for(core, id, &fence, "the later send is delivered", |row| {
            row.state == state
        })
        .await;
        let page = timeline(core, id).await;
        let own = page
            .iter()
            .find(|row| row.id == target)
            .expect("Ana's text");
        assert!(!own.retracted);
        assert_eq!(own.text, original);
        assert!(own.reactions.iter().any(|reaction| reaction.emoji == "👍"));
        let other = page
            .iter()
            .find(|row| row.id == reply)
            .expect("Ben's reply");
        assert!(!other.retracted);
        assert_eq!(other.text, "My reply");
    }

    let applied = chat
        .ana
        .core
        .retract(&chat.ana_chat, std::slice::from_ref(&target))
        .await;
    assert!(matches!(applied, Retract::Ok { count: 1 }), "{applied:?}");
    for (core, id, _) in chat.readers() {
        let row = wait_for(core, id, &target, "the deletion is delivered", |row| {
            row.retracted
        })
        .await;
        assert!(row.text.is_empty());
        assert!(row.reactions.is_empty());
        let page = timeline(core, id).await;
        assert!(page.iter().all(|row| row.text != original));
        let preview = page
            .iter()
            .find(|row| row.id == reply)
            .and_then(|row| row.reply_to.as_ref())
            .expect("the existing reply still names the deleted target");
        assert_eq!(preview.id, target);
        assert!(preview.retracted);
        assert_eq!(preview.text, None);
    }
}
