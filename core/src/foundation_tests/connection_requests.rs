//! Bind a request to the same person at key-package claim (D4; envelopes.md E4).

use crate::clock::{format_rfc3339, unix_seconds};
use crate::contacts::post_once;
use crate::outcome::{Chats, RequestAction, Requests};
use crate::store::requests::{self, RequestRow};
use crate::support::{Cell, people::make_account};
use crate::tokens::ContactToken;

#[tokio::test]
async fn a_valid_token_for_a_different_identity_never_creates_a_contact() {
    let cell = Cell::start().await;
    let ana = make_account(&cell, "Ana").await;
    let ben = make_account(&cell, "Ben").await;
    let carol = make_account(&cell, "Carol").await;
    let ben_key = ben
        .core
        .with_session(|session| Ok(session.identity))
        .await
        .unwrap();
    let carol_net = carol.core.directory_net().await.unwrap();
    let token = ContactToken::generate(&cell.addr.host);
    let now = unix_seconds();
    post_once(&carol_net, &token, format_rfc3339(now + 86_400).unwrap())
        .await
        .unwrap();
    ana.core
        .with_session(|session| {
            session.save(|tx| {
                requests::put(
                    tx,
                    &RequestRow {
                        id: "request".into(),
                        identity: ben_key,
                        handle: "ben".into(),
                        token: token.text(),
                        at: now,
                    },
                )
            })
        })
        .await
        .unwrap();

    assert_eq!(
        ana.core.accept_request("request").await,
        RequestAction::Spent
    );
    for core in [&ana.core, &ben.core, &carol.core] {
        assert!(matches!(core.chats().await, Chats::Ok { chats } if chats.is_empty()));
    }
    assert!(matches!(ana.core.requests().await, Requests::Ok { requests } if requests.is_empty()));
}
