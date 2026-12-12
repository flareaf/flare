//! On-device search over messages delivered through a real cell
//! (ARCHITECTURE.md §1; wireframe 9.7; docs/guidelines/text.md T3).

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use flare_core::Core;
use flare_core::outcome::{
    DeleteForMe, Edit, Event, Message, MessageState, Messages, Retract, SearchHit, SearchOptions,
    SearchPage, Send, SetTimer,
};
use support::people::{connect, has_message, make_account, send};
use support::{Cell, Running, eventually};

struct Conversation {
    ana: Running,
    ben: Running,
    ana_chat: String,
    ben_chat: String,
    _cell: Cell,
}

impl Conversation {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let ana = make_account(&cell, "Ana").await;
        let ben = make_account(&cell, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        Self {
            ana,
            ben,
            ana_chat,
            ben_chat,
            _cell: cell,
        }
    }

    async fn send_to_ben(&self, text: &str) -> Message {
        let message = queue(&self.ana.core, &self.ana_chat, text).await;
        has_message(&self.ben.core, &self.ben_chat, text, MessageState::Received).await;
        message
    }
}

async fn queue(core: &Core, chat_id: &str, text: &str) -> Message {
    match core.send(chat_id, text.into()).await {
        Send::Queued { message } => message,
        other => panic!("could not send {text:?}: {other:?}"),
    }
}

async fn hits(core: &Core, query: &str) -> Vec<SearchHit> {
    match core.search_page(query, SearchOptions::default()).await {
        SearchPage::Ok { messages, .. } => messages,
        other => panic!("search failed for {query:?}: {other:?}"),
    }
}

async fn assert_hit(core: &Core, query: &str, message_id: &str) {
    let messages = hits(core, query).await;
    assert_eq!(messages.len(), 1, "hits for {query:?}");
    assert_eq!(messages[0].message_id, message_id);
}

#[tokio::test]
async fn a_received_message_is_found_by_a_word_prefix() {
    let chat = Conversation::start().await;
    let text = "Release notes are in the doc";
    let sent = queue(&chat.ben.core, &chat.ben_chat, text).await;
    has_message(&chat.ana.core, &chat.ana_chat, text, MessageState::Received).await;

    let messages = hits(&chat.ana.core, "rel").await;
    let [hit] = messages.as_slice() else {
        panic!("the prefix finds one message");
    };
    assert_eq!(hit.message_id, sent.id);
    assert_eq!(hit.chat_id, chat.ana_chat);
    assert_eq!(hit.chat_name.as_deref(), Some("Ben"));
    assert!(!hit.mine);
    let segments: Vec<_> = hit
        .segments
        .iter()
        .map(|segment| (segment.text.as_str(), segment.hit))
        .collect();
    assert_eq!(
        segments,
        [("Release", true), (" notes are in the doc", false)]
    );
}

#[tokio::test]
async fn an_edited_message_is_found_by_its_new_text_only() {
    let chat = Conversation::start().await;
    let original = "Meet at the station";
    let sent = chat.send_to_ben(original).await;
    has_message(&chat.ana.core, &chat.ana_chat, original, MessageState::Sent).await;
    assert_hit(&chat.ben.core, "station", &sent.id).await;

    let revised = "Meet at the library";
    let result = chat.ana.core.edit(&chat.ana_chat, &sent.id, revised).await;
    assert!(matches!(result, Edit::Ok { .. }), "{result:?}");
    has_message(
        &chat.ben.core,
        &chat.ben_chat,
        revised,
        MessageState::Received,
    )
    .await;

    for core in [&chat.ana.core, &chat.ben.core] {
        assert!(hits(core, "station").await.is_empty());
        assert_hit(core, "library", &sent.id).await;
    }
}

#[tokio::test]
async fn a_message_deleted_from_my_devices_is_not_found() {
    let chat = Conversation::start().await;
    let sent = chat.send_to_ben("Save your copy of the itinerary").await;
    for core in [&chat.ana.core, &chat.ben.core] {
        assert_hit(core, "itinerary", &sent.id).await;
    }

    let result = chat
        .ana
        .core
        .delete_for_me(&chat.ana_chat, std::slice::from_ref(&sent.id))
        .await;
    assert!(
        matches!(result, DeleteForMe::Deleted { count: 1 }),
        "{result:?}"
    );
    assert!(hits(&chat.ana.core, "itinerary").await.is_empty());

    // Ben processes a later send before we check that he kept his copy.
    chat.send_to_ben("I'll see you there").await;
    assert_hit(&chat.ben.core, "itinerary", &sent.id).await;
}

#[tokio::test]
async fn a_chat_is_found_by_its_name() {
    let chat = Conversation::start().await;
    let SearchPage::Ok {
        chats, messages, ..
    } = chat
        .ana
        .core
        .search_page("eN", SearchOptions::default())
        .await
    else {
        panic!("search by chat name succeeds");
    };
    let [hit] = chats.as_slice() else {
        panic!("only the chat with Ben matches");
    };
    assert_eq!(hit.id, chat.ana_chat);
    assert_eq!(hit.name.as_deref(), Some("Ben"));
    assert!(messages.is_empty(), "no message contains the query");
}

#[tokio::test]
async fn fts_syntax_in_a_query_is_searched_as_words() {
    let chat = Conversation::start().await;
    let sent = chat.send_to_ben("Near the lake or river").await;
    send(&chat.ana.core, &chat.ana_chat, "Lake and river").await;
    has_message(
        &chat.ben.core,
        &chat.ben_chat,
        "Lake and river",
        MessageState::Received,
    )
    .await;

    assert_hit(&chat.ben.core, "NEAR(", &sent.id).await;
    assert_hit(&chat.ben.core, "\"NEAR(\"", &sent.id).await;
    assert_hit(&chat.ben.core, "lake OR river", &sent.id).await;
    assert!(hits(&chat.ben.core, "(*\")").await.is_empty());
}

#[tokio::test]
async fn a_retracted_message_is_not_found() {
    let chat = Conversation::start().await;
    let original = "The password is daffodil";
    let sent = chat.send_to_ben(original).await;
    has_message(&chat.ana.core, &chat.ana_chat, original, MessageState::Sent).await;
    for core in [&chat.ana.core, &chat.ben.core] {
        assert_hit(core, "daffodil", &sent.id).await;
    }

    let result = chat
        .ana
        .core
        .retract(&chat.ana_chat, std::slice::from_ref(&sent.id))
        .await;
    assert!(matches!(result, Retract::Ok { count: 1 }), "{result:?}");
    eventually("Ben sees the retraction of the exact message", || async {
        let Messages::Ok { messages, .. } =
            chat.ben.core.messages(&chat.ben_chat, None, None).await
        else {
            return None;
        };
        messages
            .iter()
            .any(|message| message.id == sent.id && message.retracted)
            .then_some(())
    })
    .await;

    for core in [&chat.ana.core, &chat.ben.core] {
        assert!(hits(core, "daffodil").await.is_empty());
    }
}

#[tokio::test]
async fn an_expired_message_is_not_found() {
    let chat = Conversation::start().await;
    let retained = chat.send_to_ben("Keep this photograph").await;
    let result = chat.ana.core.set_timer(&chat.ana_chat, Some(1)).await;
    assert!(matches!(result, SetTimer::Ok { .. }), "{result:?}");
    let expiring = queue(&chat.ana.core, &chat.ana_chat, "Disappearing photograph").await;
    assert_eq!(expiring.expires_at, Some(expiring.at + 1_000));

    // Wait for the actual sweep on the running device, not a guessed delay
    // or an observation that only works before the one-second deadline.
    eventually("Ana reports expiry of the exact message", || async {
        chat.ana
            .events
            .lock()
            .expect("Ana's events")
            .iter()
            .any(|event| {
                matches!(event, Event::MessagesRemoved { chat_id, message_ids }
                    if chat_id == &chat.ana_chat && message_ids.contains(&expiring.id))
            })
            .then_some(())
    })
    .await;

    assert_hit(&chat.ana.core, "photograph", &retained.id).await;
}
