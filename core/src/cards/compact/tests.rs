//! A display choice repaints only the views: it wakes no backup, mailbox,
//! media or roster work and raises no chat-list change
//! (docs/guidelines/app.md F3; envelopes.md E2).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::tempdir;

use super::super::{Incoming, receive};
use crate::codec::new_id;
use crate::engine::{Core, Settings};
use crate::net::CellAddr;
use crate::outcome::{CardKind, ChatKind, Event, SetCardCompact};
use crate::secrets::MemorySecrets;
use crate::session::{Failure, Session};
use crate::store::{Store, account, chats};
use crate::tokens::ContactToken;
use crate::vault::Vault;

const CHAT: &str = "room";
const CELL: &str = "cell.test";

fn session_with_card(id: &str) -> Result<Session, Failure> {
    let vault = Vault::generate();
    let store = Store::open(Path::new(":memory:"), &vault.store_key)?;
    let conn = store.conn();
    account::insert(conn, "My account", CELL, 1)?;
    chats::insert(
        conn,
        &chats::NewChat {
            id: CHAT,
            mls_group_id: b"room",
            group_id: Some("room@cell.test"),
            peer_identity: None,
            name_from_invite: None,
            kind: ChatKind::Group,
        },
        1,
    )?;
    let mut session = Session::fresh(&vault, store, CellAddr::https(CELL), Default::default())?;
    let chat = chats::by_id(session.store.conn(), CHAT)?.ok_or(Failure::State)?;
    receive(
        &mut session,
        chat,
        1,
        Incoming {
            sender: [42; 32],
            id: id.to_owned(),
            at: crate::clock::unix_millis(),
            name: "Priya Shah".into(),
            contact_token: Some(ContactToken::generate(CELL).text()),
        },
    )?;
    Ok(session)
}

/// Whether `wake` holds a permit: someone asked its worker to run.
async fn woken(wake: &tokio::sync::Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(20), wake.notified())
        .await
        .is_ok()
}

#[tokio::test]
async fn a_display_choice_wakes_no_background_work() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&heard);
    let core = Core::new(
        Settings {
            data_dir: dir.path().to_owned(),
            cell: CellAddr::https(CELL),
            server: CELL.into(),
        },
        Arc::new(MemorySecrets::default()),
        Box::new(move |event| {
            if let Ok(mut events) = events.lock() {
                events.push(event);
            }
        }),
    );
    let id = new_id();
    *core.inner.session.lock().await =
        Some(session_with_card(&id).map_err(|e| format!("fixture: {e:?}"))?);
    let SetCardCompact::Ok { message } = core
        .set_card_compact(CHAT, &id, CardKind::Contact, 0, true)
        .await
    else {
        return Err("the card is minimized".into());
    };
    assert!(
        message
            .card
            .and_then(|card| card.detail)
            .is_some_and(|d| d.compact)
    );
    // The views heard one repainted row and nothing else.
    let heard = heard.lock().map_err(|_| "events")?.clone();
    assert!(matches!(
        heard.as_slice(),
        [Event::MessagesChanged { messages, .. }] if messages.len() == 1
    ));
    // No permit was left for the media workers.
    assert!(!woken(&core.inner.media_wake).await, "media woken");
    assert!(!woken(&core.inner.wake).await, "mailbox woken");
    Ok(())
}
