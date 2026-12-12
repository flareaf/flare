//! Personal contact cards and asks in a real shared room (wireframe 9.1,
//! Q15–Q16; docs/guidelines/keys.md K3; docs/guidelines/envelopes.md E3–E4).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    Accept, Audience, ChatKind, ChatSummary, Contacts, CreateGroup, DeleteForMe, Message,
    MessageState, Messages, SendAsk, SendCard,
};
use serde_json::{json, to_value};
use support::people::{chat_named, connect, has_message, invite_link, make_account, send};
use support::{Cell, Running, eventually};

const ROOM: &str = "Picnic crew";

struct Room {
    ann: Running,
    ben: Running,
    cy: Running,
    ann_room: String,
    ben_room: String,
    cy_room: String,
}

impl Room {
    async fn launch(cell: &Cell) -> Self {
        let ann = make_account(cell, "Ann").await;
        let ben = make_account(cell, "Ben").await;
        let cy = make_account(cell, "Cy").await;
        connect(&ann, &ben).await;
        connect(&ann, &cy).await;
        let members = eventually("Ann can add Ben and Cy", || async {
            let Contacts::Ok { contacts } = ann.core.contacts().await else {
                return None;
            };
            let ids: Vec<_> = contacts
                .into_iter()
                .filter(|row| row.reachable && matches!(row.name.as_deref(), Some("Ben" | "Cy")))
                .map(|row| row.id)
                .collect();
            (ids.len() == 2).then_some(ids)
        })
        .await;
        let outcome = ann.core.create_group(ROOM, &members, false).await;
        let CreateGroup::Started { chat_id: ann_room } = outcome else {
            panic!("Ann starts the group: {outcome:?}");
        };
        let ben_room = wait_room(&ben.core).await.id;
        let cy_room = wait_room(&cy.core).await.id;
        Self {
            ann,
            ben,
            cy,
            ann_room,
            ben_room,
            cy_room,
        }
    }

    async fn offer(&self) -> Message {
        match self.ben.core.send_my_card(&self.ben_room).await {
            SendCard::Queued { message } => message,
            other => panic!("Ben sends his own card: {other:?}"),
        }
    }
}

async fn wait_room(core: &Core) -> ChatSummary {
    eventually("three people share the picnic room", || async {
        chat_named(core, ROOM)
            .await
            .filter(|chat| chat.kind == ChatKind::Group && chat.people == 3)
    })
    .await
}

async fn wait_message(core: &Core, chat: &str, id: &str) -> Message {
    eventually(&format!("message {id} arrives"), || async {
        let Messages::Ok { messages, .. } = core.messages(chat, None, None).await else {
            return None;
        };
        messages
            .into_iter()
            .find(|message| message.id == id && message.state == MessageState::Received)
    })
    .await
}

fn assert_card_projection(message: &Message, can_start: bool, host: &str) {
    let projected = to_value(message).unwrap();
    assert_eq!(projected["text"], "Ben");
    assert_eq!(
        projected["card"],
        json!({"name": "Ben", "canStart": can_start, "detail": {"compact": false, "revision": 0}})
    );
    assert!(
        !projected.to_string().contains(&format!("@{host}/")),
        "no contact bearer may cross the bridge in any field"
    );
}

#[tokio::test]
async fn contact_card_starts_one_mutual_chat_in_a_shared_room() {
    let cell = Cell::start().await;
    let room = Room::launch(&cell).await;
    assert!(chat_named(&room.cy.core, "Ben").await.is_none());
    assert!(chat_named(&room.ben.core, "Cy").await.is_none());

    let queued = room.offer().await;
    assert_card_projection(&queued, false, &cell.addr.host);
    let ann_card = wait_message(&room.ann.core, &room.ann_room, &queued.id).await;
    let cy_card = wait_message(&room.cy.core, &room.cy_room, &queued.id).await;
    assert_card_projection(&ann_card, true, &cell.addr.host);
    assert_card_projection(&cy_card, true, &cell.addr.host);

    let outcome = room.cy.core.accept_card(&room.cy_room, &cy_card.id).await;
    let Accept::Started { chat_id: cy_direct } = outcome else {
        panic!("Cy starts a new chat with Ben: {outcome:?}");
    };
    assert_eq!(
        room.ann
            .core
            .accept_card(&room.ann_room, &ann_card.id)
            .await,
        Accept::Spent
    );
    assert_mutual_chat(&room, &cy_direct).await;
    assert_person_ask(&room).await;
}

async fn assert_mutual_chat(room: &Room, cy_direct: &str) {
    let ben_direct = eventually("Ben has a direct chat with Cy", || async {
        chat_named(&room.ben.core, "Cy")
            .await
            .filter(|chat| chat.kind == ChatKind::Person)
    })
    .await;
    send(&room.cy.core, cy_direct, "I can bring a picnic blanket.").await;
    has_message(
        &room.ben.core,
        &ben_direct.id,
        "I can bring a picnic blanket.",
        MessageState::Received,
    )
    .await;
    send(&room.ben.core, &ben_direct.id, "I'll bring the basket.").await;
    has_message(
        &room.cy.core,
        cy_direct,
        "I'll bring the basket.",
        MessageState::Received,
    )
    .await;
}

async fn assert_person_ask(room: &Room) {
    let options = vec!["Park".to_owned(), "Garden".to_owned()];
    let outcome = room
        .ben
        .core
        .send_ask(&room.ben_room, "Where should we meet?", options.clone())
        .await;
    let SendAsk::Queued { message } = outcome else {
        panic!("Ben sends the room a question: {outcome:?}");
    };
    let received = wait_message(&room.cy.core, &room.cy_room, &message.id).await;
    let ask = received.ask.expect("Cy sees buttons for Ben's question");
    assert_eq!(ask.question, "Where should we meet?");
    assert_eq!(ask.options, options);
    assert_eq!(ask.audience, Audience::Group);
}

#[tokio::test]
async fn reset_my_code_revokes_an_unspent_card_after_its_source_was_erased() {
    let cell = Cell::start().await;
    let room = Room::launch(&cell).await;
    let queued = room.offer().await;
    let received = wait_message(&room.cy.core, &room.cy_room, &queued.id).await;
    assert_card_projection(&received, true, &cell.addr.host);

    assert_eq!(
        room.ben
            .core
            .delete_for_me(&room.ben_room, std::slice::from_ref(&queued.id))
            .await,
        DeleteForMe::Deleted { count: 1 }
    );
    let Messages::Ok { messages, .. } = room.ben.core.messages(&room.ben_room, None, None).await
    else {
        panic!("Ben still has the room after erasing his copy");
    };
    assert!(!messages.iter().any(|message| message.id == queued.id));

    invite_link(&room.ben.core, true).await;
    assert_eq!(
        room.cy.core.accept_card(&room.cy_room, &received.id).await,
        Accept::Spent
    );
    assert!(chat_named(&room.cy.core, "Ben").await.is_none());
}
