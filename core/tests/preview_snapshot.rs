//! A sender-approved preview through a real cell, over an owned recording
//! resolver and transport: no request before the person's consent, exactly
//! one GET after it, none for anything a reader does, and a cancelled,
//! late or edited request never sends its snapshot
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E11;
//! docs/guidelines/app.md F3).

#![allow(clippy::expect_used, clippy::panic)]

#[path = "preview_snapshot/binding.rs"]
mod binding;
#[path = "preview_snapshot/forward.rs"]
mod forward;
mod support;
#[path = "preview_snapshot/teardown.rs"]
mod teardown;

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use flare_core::Core;
use flare_core::outcome::{CommitDraft, Message, Messages, StoreDraft};
use flare_core::previews::{
    BoxFuture, Consent, GeneratePreview, Io, Network, PreparePreview, PreviewCards, PreviewCommit,
    PreviewRefusal, WebDisplay,
};
use support::people::{connect, make_account};
use support::{Cell, Running, eventually};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

const PAGE: &str = "https://news.flare-fixture.net/today";
const OTHER: &str = "https://other.flare-fixture.net/later";
const HTML: &str = "<!doctype html><html><head><title>Fallback</title>\
    <meta property=\"og:title\" content=\"Today&#39;s tides\">\
    <meta name=\"description\" content=\"High water at  noon.\">\
    <script>document.title = 'never'</script></head><body>ignored</body></html>";

/// A resolver and transport that count what reaches them and answer with
/// one fixed page; `hold`, when set, keeps a connection waiting.
struct Recording {
    lookups: AtomicUsize,
    gets: Arc<AtomicUsize>,
    hold: Option<Arc<Notify>>,
}

impl Recording {
    fn new() -> Arc<Recording> {
        Arc::new(Recording {
            lookups: AtomicUsize::new(0),
            gets: Arc::new(AtomicUsize::new(0)),
            hold: None,
        })
    }

    fn held(hold: Arc<Notify>) -> Arc<Recording> {
        Arc::new(Recording {
            hold: Some(hold),
            ..Arc::into_inner(Recording::new()).expect("a fresh recording")
        })
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.lookups.load(Ordering::SeqCst),
            self.gets.load(Ordering::SeqCst),
        )
    }
}

impl Network for Recording {
    fn resolve<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        // A documentation-free public address; nothing listens there.
        Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14))]) })
    }

    fn connect<'a>(
        &'a self,
        _address: SocketAddr,
        _host: &'a str,
    ) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        Box::pin(async move {
            if let Some(hold) = &self.hold {
                hold.notified().await;
            }
            let (client, mut site) = tokio::io::duplex(64 * 1024);
            let gets = Arc::clone(&self.gets);
            tokio::spawn(async move {
                let mut request = vec![0u8; 4096];
                let read = site.read(&mut request).await.unwrap_or(0);
                if request[..read].starts_with(b"GET /") {
                    gets.fetch_add(1, Ordering::SeqCst);
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\n\r\n{HTML}",
                    HTML.len()
                );
                let _ = site.write_all(answer.as_bytes()).await;
            });
            Ok(Box::new(client) as Box<dyn Io>)
        })
    }
}

async fn previews_on(cell: &Cell, name: &str) -> Running {
    let person = make_account(cell, name).await;
    assert!(person.core.server_info().await.link_previews());
    person
}

async fn store(core: &Core, chat: &str, revision: u64, text: &str) -> u64 {
    match core
        .store_draft(chat, revision, text, None, &[], None)
        .await
    {
        StoreDraft::Ok { revision } => revision,
        other => panic!("the draft is kept: {other:?}"),
    }
}

async fn prepare(core: &Core, chat: &str, revision: u64, text: &str, occurrence: u32) -> String {
    match core
        .prepare_link_preview(chat, text, None, revision, occurrence)
        .await
    {
        PreparePreview::Ok { request_id, .. } => request_id,
        other => panic!("a request for link {occurrence}: {other:?}"),
    }
}

async fn timeline(core: &Core, chat: &str) -> Vec<Message> {
    match core.messages(chat, None, None).await {
        Messages::Ok { messages, .. } => messages,
        other => panic!("the timeline: {other:?}"),
    }
}

async fn cards(core: &Core, chat: &str, ids: &[String]) -> PreviewCards {
    core.link_preview_cards(chat, ids).await
}

#[tokio::test]
async fn explicit_consent_required_and_no_recipient_fetch() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, from_alice) = connect(&alice, &bob).await;
    let sender = Recording::new();
    let reader = Recording::new();
    let text = format!("Look at {PAGE} and then {OTHER}");
    let revision = store(&alice.core, &to_bob, 0, &text).await;

    // Choosing a link inspects it only.
    let PreparePreview::Ok {
        request_id,
        origin,
        destination,
    } = alice
        .core
        .prepare_link_preview(&to_bob, &text, None, revision, 0)
        .await
    else {
        panic!("the first link can be previewed");
    };
    assert_eq!(origin, "https://news.flare-fixture.net");
    assert_eq!(destination, PAGE);
    assert_eq!(sender.counts(), (0, 0));

    // Declined in the host's own question: nothing is looked up, and the
    // request is spent.
    let declined = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), |_| async { false })
        .await;
    assert_eq!(declined, GeneratePreview::Declined);
    let again = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), |_| async { true })
        .await;
    assert_eq!(again, GeneratePreview::Expired);
    assert_eq!(sender.counts(), (0, 0));

    // A secret-looking or local address is never a request at all.
    let invite = "See https://flareaf.com/i/abc and https://news.flare-fixture.net/reset-password";
    for occurrence in [0, 1] {
        assert_eq!(
            alice
                .core
                .prepare_link_preview(&to_bob, invite, None, 0, occurrence)
                .await,
            PreparePreview::Ineligible
        );
    }

    // Consented: the question names the exact address, then one lookup and
    // one GET.
    let request_id = prepare(&alice.core, &to_bob, revision, &text, 0).await;
    let asked = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&asked);
    let ready = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), move |consent: Consent| {
            *seen.lock().expect("one question") = Some(consent);
            async { true }
        })
        .await;
    let GeneratePreview::Ready { handle, card } = ready else {
        panic!("a ready snapshot: {ready:?}");
    };
    assert_eq!(
        asked.lock().expect("one question").clone(),
        Some(Consent {
            origin: "https://news.flare-fixture.net".to_owned(),
            destination: PAGE.to_owned(),
        })
    );
    assert_eq!(card.host, "news.flare-fixture.net");
    assert_eq!(card.title.as_deref(), Some("Today's tides"));
    assert_eq!(card.description.as_deref(), Some("High water at noon."));
    assert_eq!(card.image, None);
    assert_eq!(sender.counts(), (1, 1));

    // The draft's own commit spends the handle; the words go unchanged.
    let PreviewCommit::Draft(CommitDraft::Queued { message, .. }) = alice
        .core
        .commit_draft_preview(&to_bob, revision, &handle)
        .await
    else {
        panic!("the draft leaves with its snapshot");
    };
    assert_eq!(message.text, text);
    // A repeated commit answers with what was queued and sends nothing new.
    assert!(matches!(
        alice.core.commit_draft_preview(&to_bob, revision, &handle).await,
        PreviewCommit::Draft(CommitDraft::Queued { message: again, .. }) if again.id == message.id
    ));

    // Bob reads the words and the card his device accepted, contacting no
    // one, however often he looks.
    let id = message.id.clone();
    eventually("Bob has the text", || async {
        timeline(&bob.core, &from_alice)
            .await
            .into_iter()
            .find(|received| received.id == id && received.text == text)
    })
    .await;
    for _ in 0..3 {
        let PreviewCards::Ok { cards: shown } =
            cards(&bob.core, &from_alice, std::slice::from_ref(&id)).await
        else {
            panic!("Bob's cards");
        };
        assert_eq!(shown.len(), 1);
        assert_eq!(
            shown[0].display,
            WebDisplay::Shown {
                card: card.clone(),
                revision: 0
            }
        );
        let _ = timeline(&bob.core, &from_alice).await;
    }
    assert_eq!(reader.counts(), (0, 0));
    assert_eq!(sender.counts(), (1, 1));

    // Alice's own copy carries the same card.
    let PreviewCards::Ok { cards: mine } = cards(&alice.core, &to_bob, &[id]).await else {
        panic!("Alice's cards");
    };
    assert_eq!(mine.len(), 1);
}

#[tokio::test]
async fn late_or_edited_ticket_never_sends_metadata() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = previews_on(&cell, "Alice").await;
    let bob = previews_on(&cell, "Bob").await;
    let (to_bob, from_alice) = connect(&alice, &bob).await;
    let sender = Recording::new();

    // Ready, then the words change: the snapshot no longer matches and
    // nothing is queued; the edited draft is kept.
    let text = format!("Read {PAGE}");
    let first = store(&alice.core, &to_bob, 0, &text).await;
    let request_id = prepare(&alice.core, &to_bob, first, &text, 0).await;
    let GeneratePreview::Ready { handle, .. } = alice
        .core
        .generate_link_preview(&request_id, sender.as_ref(), |_| async { true })
        .await
    else {
        panic!("a ready snapshot");
    };
    let edited = format!("Read {PAGE} tonight");
    let second = store(&alice.core, &to_bob, first, &edited).await;
    assert_eq!(
        alice
            .core
            .commit_draft_preview(&to_bob, second, &handle)
            .await,
        PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable)
    );
    assert!(
        timeline(&alice.core, &to_bob)
            .await
            .iter()
            .all(|m| m.text != edited)
    );
    // Spent, the handle is no second chance either.
    assert_eq!(
        alice
            .core
            .commit_draft_preview(&to_bob, second, &handle)
            .await,
        PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable)
    );

    // Cancelled while the site is still answering: the request ends and
    // its late result is dropped; no handle exists to send.
    let hold = Arc::new(Notify::new());
    let slow = Recording::held(Arc::clone(&hold));
    let request_id = prepare(&alice.core, &to_bob, second, &edited, 0).await;
    let core = alice.core.clone();
    let (id, network) = (request_id.clone(), Arc::clone(&slow));
    let pending = tokio::spawn(async move {
        core.generate_link_preview(&id, network.as_ref(), |_| async { true })
            .await
    });
    eventually("the request is in flight", || async {
        (slow.counts().0 == 1).then_some(())
    })
    .await;
    assert_eq!(
        alice.core.cancel_link_preview(&request_id).await,
        flare_core::previews::CancelPreview::Ok
    );
    hold.notify_one();
    assert_eq!(
        pending.await.expect("the request ends"),
        GeneratePreview::Expired
    );
    assert_eq!(slow.counts().1, 0);

    // With no snapshot to send the draft stays, and the person sends the
    // link as text with the ordinary commit of the same revision, once.
    assert_eq!(
        alice
            .core
            .commit_draft_preview(&to_bob, second, "no-such-handle")
            .await,
        PreviewCommit::Preview(PreviewRefusal::PreviewUnavailable)
    );
    let CommitDraft::Queued { message, .. } = alice.core.commit_chat_draft(&to_bob, second).await
    else {
        panic!("the text leaves without a snapshot");
    };
    let id = message.id.clone();
    eventually("Bob has the edited text", || async {
        timeline(&bob.core, &from_alice)
            .await
            .into_iter()
            .find(|received| received.id == id && received.text == edited)
    })
    .await;
    assert_eq!(
        cards(&bob.core, &from_alice, &[id]).await,
        PreviewCards::Ok { cards: Vec::new() }
    );
    assert_eq!(sender.counts(), (1, 1));
}
