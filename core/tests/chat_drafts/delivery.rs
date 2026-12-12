//! A failed text's words change only when the message send's own refusal
//! proves no attempt of them was taken, and only at the version the person
//! saw; a lost answer, or a crash with a post on its way, keeps the exact
//! bytes and key (docs/guidelines/delivery.md D15–D17; envelopes.md E1).
//! Each fault is proven to have hit the text's own post first.

use std::sync::Arc;

use flare_core::Draft;
use flare_core::outcome::{Event, Message, MessageState, Retry, ReviseText, Send, TextFormat};
use tokio::sync::Notify;

use super::{arrived, copies, settled, timeline};
use crate::support::people::{connect, create_account, make_account, send};
use crate::support::proxy::{BlobFault, Proxy, Seen};
use crate::support::{Cell, Device, Running, eventually};

const WARM: &str = "Fixture before the fault";
const REFUSED: &str = "Fixture the cell refused";
const AGAIN: &str = "Fixture refused once more";
const REVISED: &str = "Fixture revised words";
const MAYBE: &str = "Fixture with a lost answer";
const CRASH: &str = "Fixture posted at the crash";
const QUOTING: &str = "Fixture replying to the refused text";

/// Every view of `id` Ana's app was sent, in order.
fn views(events: &[Event], id: &str) -> Vec<Message> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::MessagesChanged { messages, .. } => Some(messages),
            _ => None,
        })
        .flatten()
        .filter(|message| message.id == id)
        .cloned()
        .collect()
}

/// An application post to a group, not a commit.
pub(super) fn message_post(seen: &Seen) -> Option<&str> {
    let path = seen.request.strip_prefix("POST ")?.split(' ').next()?;
    (path.starts_with("/v1/groups/") && path.ends_with("/messages")).then_some(path)
}

/// The message send's own refusal (`message_too_large` in
/// server/src/api/delivery/groups.rs), given before the cell takes anything.
pub(super) fn too_large() -> BlobFault {
    BlobFault::Refuse {
        status: 413,
        code: "message_too_large",
        retry_after: None,
        after_forward: false,
    }
}

/// Ana behind a proxy and Ben, connected, and the path of Ana's posts.
struct Pair {
    proxy: Proxy,
    ana: Running,
    ben: Running,
    ana_chat: String,
    ben_chat: String,
    /// `POST <path> `: the request line prefix of Ana's posts to the chat.
    post: String,
    ana_install: Device,
    cell: Cell,
}

impl Pair {
    async fn start() -> Self {
        let cell = Cell::start().await;
        let proxy = Proxy::start_streaming_mailbox(cell.port).await;
        let mut addr = cell.addr.clone();
        addr.base.clone_from(&proxy.base);
        let ana_install = Device::new(&addr);
        let ana = ana_install.start();
        create_account(&ana.core, "Ana").await;
        let ben = make_account(&cell, "Ben").await;
        let (ana_chat, ben_chat) = connect(&ana, &ben).await;
        let mark = proxy.seen.lock().expect("the proxy's log").len();
        send(&ana.core, &ana_chat, WARM).await;
        arrived(&ben.core, &ben_chat, WARM, MessageState::Received).await;
        let path = eventually("Ana's text was posted", || async {
            proxy.seen.lock().expect("the proxy's log")[mark..]
                .iter()
                .filter(|seen| seen.status.contains(" 202 "))
                .find_map(message_post)
                .map(str::to_owned)
        })
        .await;
        Self {
            proxy,
            ana,
            ben,
            ana_chat,
            ben_chat,
            post: format!("POST {path} "),
            ana_install,
            cell,
        }
    }

    fn refuse_next(&self) {
        self.proxy.fault(&self.post, too_large());
    }

    /// Posts to the chat seen since `mark`.
    fn posts_since(&self, mark: usize) -> Vec<Seen> {
        posts(&self.proxy, &self.post, mark)
    }

    fn mark(&self) -> usize {
        self.proxy.seen.lock().expect("the proxy's log").len()
    }
}

fn posts(proxy: &Proxy, post: &str, mark: usize) -> Vec<Seen> {
    proxy.seen.lock().expect("the proxy's log")[mark..]
        .iter()
        .filter(|seen| seen.request.starts_with(post))
        .cloned()
        .collect()
}

async fn failed(core: &flare_core::Core, chat: &str, text: &str) -> Message {
    arrived(core, chat, text, MessageState::Failed).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_text_is_revised_in_place_once_and_only_at_the_version_seen() {
    let pair = Pair::start().await;
    let core = &pair.ana.core;
    let mark = pair.mark();
    pair.refuse_next();
    send(core, &pair.ana_chat, REFUSED).await;
    let refused = failed(core, &pair.ana_chat, REFUSED).await;
    let first = pair.posts_since(mark);
    assert!(
        first.len() == 1 && !first[0].lost && first[0].status.contains(" 413 "),
        "one post, refused by the send itself: {first:?}"
    );
    let v1 = refused
        .revision
        .expect("the send's own refusal proves nothing was taken");
    // A reply quoting the failed text goes out at once.
    let quoting = Draft {
        text: QUOTING.into(),
        reply_to: Some(refused.id.clone()),
        mentions: Vec::new(),
    };
    let Send::Queued { message: reply } = core.send(&pair.ana_chat, quoting).await else {
        panic!("the reply is queued");
    };
    arrived(core, &pair.ana_chat, QUOTING, MessageState::Sent).await;

    // Revised and refused again: a second version, also provably not taken.
    pair.refuse_next();
    let ReviseText::Queued { message } = core
        .revise_failed_text(&pair.ana_chat, &refused.id, v1, AGAIN, None, &[])
        .await
    else {
        panic!("the refused text is revised");
    };
    assert_eq!(
        (message.id.as_str(), message.order, message.revision),
        (refused.id.as_str(), refused.order, None),
        "the same message, in its place, sending again"
    );
    let v2 = failed(core, &pair.ana_chat, AGAIN)
        .await
        .revision
        .expect("a second refusal");
    assert_ne!(v1, v2);
    // A delayed edit of the first version cannot overwrite the second.
    assert_eq!(
        core.revise_failed_text(&pair.ana_chat, &refused.id, v1, "late", None, &[])
            .await,
        ReviseText::Stale
    );
    assert_eq!(
        timeline(core, &pair.ana_chat)
            .await
            .into_iter()
            .find(|row| row.id == refused.id)
            .map(|row| row.text),
        Some(AGAIN.to_owned())
    );

    let ReviseText::Queued { .. } = core
        .revise_failed_text(
            &pair.ana_chat,
            &refused.id,
            v2,
            REVISED,
            Some(TextFormat::V1),
            &[],
        )
        .await
    else {
        panic!("the current version is revised");
    };
    let heard = arrived(
        &pair.ben.core,
        &pair.ben_chat,
        REVISED,
        MessageState::Received,
    )
    .await;
    assert_eq!(heard.id, refused.id);
    let sent = arrived(core, &pair.ana_chat, REVISED, MessageState::Sent).await;
    assert!(sent.revision.is_none());
    settled(core, &pair.ana_chat).await;
    // The reply's quote was redrawn with each revision, at its version.
    let events = pair.ana.events.lock().expect("events").clone();
    let quotes: Vec<_> = views(&events, &reply.id)
        .into_iter()
        .filter_map(|view| view.reply_to)
        .map(|quote| (quote.text, quote.text_version))
        .collect();
    assert!(
        quotes.ends_with(&[(Some(REVISED.to_owned()), Some(2))]),
        "the quote shows the revised words: {quotes:?}"
    );
    let shown = timeline(core, &pair.ana_chat).await;
    let quote = shown
        .iter()
        .find(|row| row.id == reply.id)
        .and_then(|row| row.reply_to.as_ref());
    assert_eq!(quote.and_then(|quote| quote.text.as_deref()), Some(REVISED));
    // Its Sending view was sent before the flusher's Sent one.
    let states: Vec<_> = views(&events, &refused.id)
        .into_iter()
        .filter(|view| view.text == REVISED)
        .map(|view| view.state)
        .collect();
    assert_eq!(
        states.first(),
        Some(&MessageState::Sending),
        "queued first: {states:?}"
    );
    assert_eq!(copies(&pair.ben.core, &pair.ben_chat, REVISED).await, 1);
    for gone in [REFUSED, AGAIN] {
        assert_eq!(copies(&pair.ben.core, &pair.ben_chat, gone).await, 0);
    }
    assert_eq!(
        core.revise_failed_text(&pair.ana_chat, &refused.id, v2, "again", None, &[])
            .await,
        ReviseText::Unavailable
    );
    pair.cell.assert_never_logged(&[REFUSED, AGAIN, REVISED]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_is_only_ever_replayed_byte_for_byte() {
    let pair = Pair::start().await;
    let core = &pair.ana.core;
    let mark = pair.mark();
    // The cell takes the first post but its answer is lost; the retry
    // after that uncertainty is refused.
    let (arrived_at, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    pair.proxy.fault(
        &pair.post,
        BlobFault::HoldAndLose {
            arrived: Arc::clone(&arrived_at),
            release: Arc::clone(&release),
        },
    );
    pair.refuse_next();
    tokio::spawn(async move {
        arrived_at.notified().await;
        release.notify_one();
    });
    send(core, &pair.ana_chat, MAYBE).await;
    let maybe = failed(core, &pair.ana_chat, MAYBE).await;
    arrived(
        &pair.ben.core,
        &pair.ben_chat,
        MAYBE,
        MessageState::Received,
    )
    .await;
    assert!(maybe.revision.is_none(), "a lost answer is no proof");
    // Whatever version is named, an unknown outcome is never replaced.
    assert_eq!(
        core.revise_failed_text(&pair.ana_chat, &maybe.id, 1, REVISED, None, &[])
            .await,
        ReviseText::Unknown
    );
    // Retry replays the very bytes under the very key; the cell answers
    // from what it kept.
    assert!(matches!(
        core.retry(&pair.ana_chat, &maybe.id).await,
        Retry::Queued { .. }
    ));
    arrived(core, &pair.ana_chat, MAYBE, MessageState::Sent).await;
    settled(core, &pair.ana_chat).await;
    let wire: Vec<_> = pair
        .posts_since(mark)
        .into_iter()
        .map(|seen| (seen.lost, seen.status, seen.message_wire))
        .collect();
    assert_eq!(wire.len(), 3, "lost, refused, replayed: {wire:?}");
    assert!(wire[0].0 && wire[1].1.contains(" 413 ") && wire[2].1.contains(" 202 "));
    assert!(wire[0].2.is_some());
    assert!(
        wire.iter().all(|post| post.2 == wire[0].2),
        "one key and one ciphertext for every attempt"
    );
    assert_eq!(copies(&pair.ben.core, &pair.ben_chat, REVISED).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_on_its_way_at_a_crash_is_never_revisable_after_restart() {
    let pair = Pair::start().await;
    let mark = pair.mark();
    let (arrived_at, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    pair.proxy.fault(
        &pair.post,
        BlobFault::Hold {
            arrived: Arc::clone(&arrived_at),
            release: Arc::clone(&release),
        },
    );
    pair.refuse_next();
    send(&pair.ana.core, &pair.ana_chat, CRASH).await;
    arrived_at.notified().await;
    // Ana's app dies with the post on its way; the cell then takes it.
    let Pair {
        proxy,
        ana,
        ben,
        ana_chat,
        ben_chat,
        post,
        ana_install,
        cell,
    } = pair;
    ana.stop().await;
    release.notify_one();
    arrived(&ben.core, &ben_chat, CRASH, MessageState::Received).await;

    let ana = ana_install.start();
    let crashed = failed(&ana.core, &ana_chat, CRASH).await;
    let seen = posts(&proxy, &post, mark);
    assert_eq!(seen.len(), 2, "the held post, then the refused retry");
    assert!(seen[1].status.contains(" 413 "));
    assert_eq!(
        seen[0].message_wire, seen[1].message_wire,
        "the same bytes and key"
    );
    assert!(crashed.revision.is_none());
    let texts: Vec<_> = timeline(&ben.core, &ben_chat)
        .await
        .into_iter()
        .filter(|message| message.text == CRASH || message.text == REVISED)
        .map(|message| message.text)
        .collect();
    assert_eq!(texts, [CRASH]);
    drop(cell);
}
