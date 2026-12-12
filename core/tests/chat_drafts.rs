//! A person's drafts through a real cell: one per chat, kept only on this
//! device across a restart, sent once per saved revision through the same
//! gates as a send, and a failed text revised only when the cell provably
//! never took it (docs/guidelines/envelopes.md E1–E3; app.md F3;
//! delivery.md D15–D17; text.md T2).

#![allow(clippy::expect_used, clippy::panic)]

#[path = "chat_drafts/composer.rs"]
mod composer;
#[path = "chat_drafts/delivery.rs"]
mod delivery;
#[path = "chat_drafts/epoch.rs"]
mod epoch;
#[path = "chat_drafts/order.rs"]
mod order;
mod support;

use flare_core::Core;
use flare_core::outcome::{
    ChatDraft, ChatSummary, Chats, CommitDraft, DraftMention, LoadDraft, Message, MessageState,
    Messages, Retract, StoreDraft, TextFormat,
};
use support::people::{connect, create_account, make_account, send};
use support::{Cell, Device, eventually};

const QUOTED: &str = "Fixture to reply to";
const FOR_BEN: &str = "Fixture draft for Ben";
const FOR_CY: &str = "Fixture draft for Cy";
const LATER: &str = "Fixture later words for Ben";

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("no timeline: {other:?}"),
    }
}

/// Waits for `text` in `chat` in `state`.
async fn arrived(core: &Core, chat: &str, text: &str, state: MessageState) -> Message {
    eventually(&format!("{text:?} is {state:?}"), || async {
        timeline(core, chat)
            .await
            .into_iter()
            .find(|message| message.text == text && message.state == state)
    })
    .await
}

/// How many messages of `chat` read `text`.
async fn copies(core: &Core, chat: &str, text: &str) -> usize {
    timeline(core, chat)
        .await
        .iter()
        .filter(|message| message.text == text)
        .count()
}

async fn summaries(core: &Core) -> Vec<ChatSummary> {
    match core.chats().await {
        Chats::Ok { chats } => chats,
        Chats::Failed => panic!("no chat list"),
    }
}

async fn draft(core: &Core, chat: &str) -> ChatDraft {
    match core.load_draft(chat).await {
        LoadDraft::Ok { draft } => draft,
        other => panic!("no draft: {other:?}"),
    }
}

/// Stores `text` over `revision` and gives the new revision.
async fn keep(core: &Core, chat: &str, revision: u64, text: &str) -> u64 {
    keep_with(core, chat, revision, text, &[], None).await
}

async fn keep_with(
    core: &Core,
    chat: &str,
    revision: u64,
    text: &str,
    mentions: &[DraftMention],
    reply_to: Option<&str>,
) -> u64 {
    match core
        .store_draft(
            chat,
            revision,
            text,
            Some(TextFormat::V1),
            mentions,
            reply_to,
        )
        .await
    {
        StoreDraft::Ok { revision } => revision,
        other => panic!("{text:?} was not kept: {other:?}"),
    }
}

/// Waits until nothing of `chat` waits in the outbox.
async fn settled(core: &Core, chat: &str) {
    eventually("the outbox is empty", || async {
        (!core.sending(chat).await).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_stays_with_its_chat_on_this_device_across_a_restart_and_sends_once() {
    let cell = Cell::start().await;
    let ana_install = Device::new(&cell.addr);
    let ana = ana_install.start();
    create_account(&ana.core, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let cy = make_account(&cell, "Cy").await;
    let (with_ben, ben_chat) = connect(&ana, &ben).await;
    let (with_cy, _) = connect(&ana, &cy).await;
    send(&ben.core, &ben_chat, QUOTED).await;
    let target = arrived(&ana.core, &with_ben, QUOTED, MessageState::Received).await;
    let before = summaries(&ana.core).await;
    assert!(before.iter().all(|chat| !chat.draft));

    let for_ben = keep_with(&ana.core, &with_ben, 0, FOR_BEN, &[], Some(&target.id)).await;
    let for_cy = keep(&ana.core, &with_cy, 0, FOR_CY).await;
    assert!(for_cy > for_ben, "one clock for the account");
    // A marker on the list, never a new order, an unread count or a send.
    let after = summaries(&ana.core).await;
    let shape = |chats: &[ChatSummary]| -> Vec<(String, u32)> {
        chats
            .iter()
            .map(|chat| (chat.id.clone(), chat.unread))
            .collect()
    };
    assert_eq!(shape(&after), shape(&before));
    assert!(after.iter().all(|chat| chat.draft));
    assert!(!ana.core.sending(&with_ben).await && !ana.core.sending(&with_cy).await);

    // Restarting brings back each chat's own draft, its reply read anew.
    ana.stop().await;
    let ana = ana_install.start();
    let restored = draft(&ana.core, &with_ben).await;
    assert_eq!(
        (restored.revision, restored.text.as_str()),
        (for_ben, FOR_BEN)
    );
    assert_eq!(restored.text_format, Some(TextFormat::V1));
    assert!(!restored.reply_gone);
    let quote = restored.reply_to.expect("the reply is restored by id");
    assert_eq!(quote.text.as_deref(), Some(QUOTED));
    let other = draft(&ana.core, &with_cy).await;
    assert_eq!((other.text.as_str(), other.reply_to), (FOR_CY, None));
    assert!(!other.reply_gone, "no reply was picked there");
    // The quote is the live message, never a copy: deleted, it is gone.
    assert_eq!(
        ben.core
            .retract(&ben_chat, std::slice::from_ref(&target.id))
            .await,
        Retract::Ok { count: 1 }
    );
    eventually("the deleted reply leaves the draft, said so", || async {
        let saved = draft(&ana.core, &with_ben).await;
        (saved.reply_to.is_none() && saved.reply_gone).then_some(())
    })
    .await;

    let CommitDraft::Queued { message, revision } =
        ana.core.commit_chat_draft(&with_ben, for_ben).await
    else {
        panic!("the saved revision is sent");
    };
    assert_eq!(message.text, FOR_BEN);
    assert!(message.reply_to.is_none(), "a deleted target is no reply");
    assert!(revision > for_cy, "the spent draft has a new revision");
    // Committing that revision again names the same message and revision.
    let CommitDraft::Queued {
        message: again,
        revision: same,
    } = ana.core.commit_chat_draft(&with_ben, for_ben).await
    else {
        panic!("a repeated commit answers with what was queued");
    };
    assert_eq!((again.id.as_str(), same), (message.id.as_str(), revision));
    let cleared = draft(&ana.core, &with_ben).await;
    assert_eq!((cleared.revision, cleared.text.as_str()), (revision, ""));
    let listed = summaries(&ana.core).await;
    let marked = |id: &str| listed.iter().any(|chat| chat.id == id && chat.draft);
    assert!(!marked(&with_ben) && marked(&with_cy));
    arrived(&ben.core, &ben_chat, FOR_BEN, MessageState::Received).await;
    arrived(&ana.core, &with_ben, FOR_BEN, MessageState::Sent).await;
    settled(&ana.core, &with_ben).await;
    // Delivered now, a repeat still names it and sends nothing.
    let CommitDraft::Queued {
        message: again,
        revision: same,
    } = ana.core.commit_chat_draft(&with_ben, for_ben).await
    else {
        panic!("a repeat after delivery answers with what was queued");
    };
    assert_eq!((again.id.as_str(), same), (message.id.as_str(), revision));
    // Once a later write holds the draft, a replay reports no send at all.
    let newer = keep(&ana.core, &with_ben, revision, LATER).await;
    assert_eq!(
        ana.core.commit_chat_draft(&with_ben, for_ben).await,
        CommitDraft::Conflict { revision: newer }
    );
    assert_eq!(draft(&ana.core, &with_ben).await.text, LATER);
    assert_eq!(copies(&ben.core, &ben_chat, FOR_BEN).await, 1);
    cell.assert_never_logged(&[FOR_BEN, FOR_CY, QUOTED, LATER]);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_writers_and_a_racing_commit_send_the_intended_revision_once_or_conflict() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let (chat, ben_chat) = connect(&ana, &ben).await;
    let core = &ana.core;

    // Two writers from the same revision: the second learns the first's.
    let first = keep(core, &chat, 0, "Fixture first writer").await;
    assert_eq!(
        core.store_draft(&chat, 0, "Fixture second writer", None, &[], None)
            .await,
        StoreDraft::Conflict { revision: first }
    );
    // A commit of a revision a newer write replaced sends nothing.
    let second = keep(core, &chat, first, "Fixture newer words").await;
    assert_eq!(
        core.commit_chat_draft(&chat, first).await,
        CommitDraft::Conflict { revision: second }
    );

    // A write and a commit of the same revision race: exactly one wins.
    let (written, committed) = tokio::join!(
        core.store_draft(&chat, second, "Fixture racing words", None, &[], None),
        core.commit_chat_draft(&chat, second),
    );
    let sent = match (written, committed) {
        (StoreDraft::Ok { revision }, CommitDraft::Conflict { revision: current }) => {
            assert_eq!(revision, current);
            let CommitDraft::Queued { message, .. } = core.commit_chat_draft(&chat, revision).await
            else {
                panic!("the winning write is sent");
            };
            message
        }
        (
            StoreDraft::Conflict { revision },
            CommitDraft::Queued {
                message,
                revision: spent,
            },
        ) => {
            assert_eq!(revision, spent);
            message
        }
        other => panic!("both or neither won: {other:?}"),
    };
    arrived(&ben.core, &ben_chat, &sent.text, MessageState::Received).await;
    settled(core, &chat).await;
    let texts: Vec<String> = timeline(&ben.core, &ben_chat)
        .await
        .into_iter()
        .filter(|message| message.text.starts_with("Fixture"))
        .map(|message| message.text)
        .collect();
    assert_eq!(texts, [sent.text], "one message, and only it");

    // Clearing is a revision too; it has nothing to send.
    let current = draft(core, &chat).await.revision;
    let cleared = keep(core, &chat, current, " \n ").await;
    assert_eq!(
        core.commit_chat_draft(&chat, cleared).await,
        CommitDraft::Empty
    );
    assert!(!summaries(core).await.iter().any(|row| row.draft));

    // Over one message's limit a draft is kept but not sent as text, and
    // stays for another way to send it; past 1 MiB nothing is kept.
    let long = "x".repeat(9_000);
    let kept = keep(core, &chat, cleared, &long).await;
    assert_eq!(
        core.commit_chat_draft(&chat, kept).await,
        CommitDraft::TooLong
    );
    assert_eq!(draft(core, &chat).await.text.len(), 9_000);
    assert_eq!(
        core.store_draft(&chat, kept, &"x".repeat(1_048_577), None, &[], None)
            .await,
        StoreDraft::TooLong
    );
    assert_eq!(draft(core, &chat).await.revision, kept);
    // Raw source is bounded before cleaning: hidden characters that would
    // clean away to nothing are refused whole, and the draft stays.
    assert_eq!(
        core.store_draft(&chat, kept, &"\u{0}".repeat(2_097_153), None, &[], None)
            .await,
        StoreDraft::TooLong
    );
    assert_eq!(draft(core, &chat).await.text.len(), 9_000);
}
