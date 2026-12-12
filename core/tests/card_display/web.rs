//! A web preview hidden on one reader's device only, the device's switch
//! over every web preview, and what a retraction leaves to show, with the
//! site contacted only by the sender's one request per message
//! (docs/guidelines/release.md R9; docs/guidelines/envelopes.md E2, E11;
//! docs/guidelines/app.md F3).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use flare_core::Core;
use flare_core::outcome::{CardKind, CommitDraft, LoadDraft, Retract, SetCardCompact, StoreDraft};
use flare_core::previews::{
    BoxFuture, GeneratePreview, Io, MessageCard, Network, PreparePreview, PreviewCards,
    PreviewCommit, WebDisplay, WebPreviewDisplay,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::support::people::{connect, create_account, make_account};
use super::support::{Cell, Device, eventually};
use super::{arrived, set};

const PAGE: &str = "https://news.flare-fixture.net/today";
const HTML: &str = "<!doctype html><html><head>\
    <meta property=\"og:title\" content=\"Today's tides\"></head><body></body></html>";

/// The one site, counting the GETs that reach it.
struct Site {
    gets: Arc<AtomicUsize>,
}

impl Network for Site {
    fn resolve<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14))]) })
    }

    fn connect<'a>(
        &'a self,
        _address: SocketAddr,
        _host: &'a str,
    ) -> BoxFuture<'a, io::Result<Box<dyn Io>>> {
        let gets = Arc::clone(&self.gets);
        Box::pin(async move {
            let (client, mut site) = tokio::io::duplex(64 * 1024);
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

/// One text with the page's preview, sent through the person's consent.
async fn send(core: &Core, chat: &str, text: &str, site: &Site) -> String {
    let LoadDraft::Ok { draft } = core.load_draft(chat).await else {
        panic!("the draft is read");
    };
    let StoreDraft::Ok { revision } = core
        .store_draft(chat, draft.revision, text, None, &[], None)
        .await
    else {
        panic!("the draft is kept");
    };
    let PreparePreview::Ok { request_id, .. } = core
        .prepare_link_preview(chat, text, None, revision, 0)
        .await
    else {
        panic!("the link can be previewed");
    };
    let GeneratePreview::Ready { handle, .. } = core
        .generate_link_preview(&request_id, site, |_| async { true })
        .await
    else {
        panic!("a ready snapshot");
    };
    let PreviewCommit::Draft(CommitDraft::Queued { message, .. }) =
        core.commit_draft_preview(chat, revision, &handle).await
    else {
        panic!("the text leaves with its preview");
    };
    message.id
}

/// Each message's display, in the order asked.
async fn drawn(core: &Core, chat: &str, ids: &[String]) -> Vec<WebDisplay> {
    let PreviewCards::Ok { cards } = core.link_preview_cards(chat, ids).await else {
        panic!("the cards are read");
    };
    cards
        .into_iter()
        .map(|MessageCard { display, .. }| display)
        .collect()
}

fn is_shown(display: &WebDisplay) -> bool {
    matches!(display, WebDisplay::Shown { card, revision: 0 } if card.title.as_deref() == Some("Today's tides"))
}

#[tokio::test]
async fn hiding_a_web_preview_is_this_devices_alone() {
    let cell = Cell::start_with(&[("FLARE_LINK_PREVIEWS", "on")]).await;
    let alice = make_account(&cell, "Alice").await;
    let bob_install = Device::new(&cell.addr);
    let bob = bob_install.start();
    create_account(&bob.core, "Bob").await;
    let cy = make_account(&cell, "Cy").await;
    let (to_bob, from_alice) = connect(&alice, &bob).await;
    let (to_cy, cy_from_alice) = connect(&alice, &cy).await;
    let site = Site {
        gets: Arc::new(AtomicUsize::new(0)),
    };

    // Two messages to each reader, the same page in each.
    let mut to_bob_ids = Vec::new();
    let mut to_cy_ids = Vec::new();
    for text in [format!("Tides {PAGE}"), format!("Again {PAGE}")] {
        to_bob_ids.push(send(&alice.core, &to_bob, &text, &site).await);
        to_cy_ids.push(send(&alice.core, &to_cy, &text, &site).await);
    }
    for id in &to_bob_ids {
        arrived(&bob.core, &from_alice, id).await;
    }
    for id in &to_cy_ids {
        arrived(&cy.core, &cy_from_alice, id).await;
    }
    let sent = site.gets.load(Ordering::SeqCst);
    assert_eq!(sent, 4, "one request per message, all the sender's");
    assert!(
        drawn(&bob.core, &from_alice, &to_bob_ids)
            .await
            .iter()
            .all(is_shown)
    );

    // Bob hides the first; the same page in the second stays.
    let hidden = set(&bob.core, &from_alice, &to_bob_ids[0], CardKind::Web, true).await;
    assert!(hidden.is_ok_and(|message| message.text.contains(PAGE)));
    let bob_view = drawn(&bob.core, &from_alice, &to_bob_ids).await;
    assert_eq!(bob_view[0], WebDisplay::Hidden { revision: 0 });
    assert!(is_shown(&bob_view[1]));

    // Off withholds every card and no Show gets past it; On brings back
    // only the one not hidden, across a restart too.
    assert_eq!(
        bob.core.set_web_preview_display(false).await,
        WebPreviewDisplay::Ok { shown: false }
    );
    assert_eq!(
        drawn(&bob.core, &from_alice, &to_bob_ids).await,
        vec![WebDisplay::Off, WebDisplay::Off]
    );
    assert_eq!(
        set(&bob.core, &from_alice, &to_bob_ids[0], CardKind::Web, false)
            .await
            .err(),
        Some(SetCardCompact::Ineligible)
    );
    bob.stop().await;
    let bob = bob_install.start();
    assert_eq!(
        bob.core.web_preview_display().await,
        WebPreviewDisplay::Ok { shown: false }
    );
    bob.core.set_web_preview_display(true).await;
    let bob_view = drawn(&bob.core, &from_alice, &to_bob_ids).await;
    assert_eq!(bob_view[0], WebDisplay::Hidden { revision: 0 });
    assert!(is_shown(&bob_view[1]));

    // Cy and Alice draw every card, whatever Bob chose.
    assert!(
        drawn(&cy.core, &cy_from_alice, &to_cy_ids)
            .await
            .iter()
            .all(is_shown)
    );
    assert!(
        drawn(&alice.core, &to_bob, &to_bob_ids)
            .await
            .iter()
            .all(is_shown)
    );

    // Bob hides the second too, then Alice retracts it: its choice leaves
    // with the words, and nothing is left there to show or hide.
    set(&bob.core, &from_alice, &to_bob_ids[1], CardKind::Web, true)
        .await
        .expect("Bob hides the second");
    assert_eq!(
        alice.core.retract(&to_bob, &to_bob_ids[1..]).await,
        Retract::Ok { count: 1 }
    );
    eventually("Bob's copy is retracted", || async {
        let PreviewCards::Ok { cards } = bob
            .core
            .link_preview_cards(&from_alice, &to_bob_ids[1..])
            .await
        else {
            return None;
        };
        cards.is_empty().then_some(())
    })
    .await;
    assert_eq!(
        set(&bob.core, &from_alice, &to_bob_ids[1], CardKind::Web, true)
            .await
            .err(),
        Some(SetCardCompact::Ineligible)
    );
    // Show brings back only the local snapshot still held.
    let back = set(&bob.core, &from_alice, &to_bob_ids[0], CardKind::Web, false).await;
    assert!(back.is_ok());
    assert!(is_shown(
        &drawn(&bob.core, &from_alice, &to_bob_ids[..1]).await[0]
    ));
    assert_eq!(
        site.gets.load(Ordering::SeqCst),
        sent,
        "no reader contacted the site"
    );
}
