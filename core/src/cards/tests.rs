//! Card presentation and claim boundaries (wireframe 9.1, Q15; E2–E4).

use std::path::Path;

use tempfile::tempdir;

use super::*;
use crate::engine::Settings;
use crate::net::CellAddr;
use crate::outcome::ChatKind;
use crate::secrets::MemorySecrets;
use crate::store::Store;
use crate::vault::Vault;

const CHAT: &str = "room";
const CELL: &str = "cell.test";
const ISSUER: [u8; 32] = [42; 32];

fn fixture() -> Result<Session, Failure> {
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
    Session::fresh(&vault, store, CellAddr::https(CELL), Default::default())
}

fn inbound(
    session: &mut Session,
    id: &str,
    seq: u64,
    at: u64,
    contact_token: Option<String>,
) -> Result<Vec<Event>, Failure> {
    let chat = chats::by_id(session.store.conn(), CHAT)?.ok_or(Failure::State)?;
    receive(
        session,
        chat,
        seq,
        Incoming {
            sender: ISSUER,
            id: id.to_owned(),
            at,
            name: "  Priya Shah  ".into(),
            contact_token,
        },
    )
}

#[test]
fn card_without_token_cannot_start() -> Result<(), Failure> {
    let mut session = fixture()?;
    let at = unix_millis();
    for (id, seq, token) in [("missing", 1, None), ("bad", 2, Some("bad token".into()))] {
        let events = inbound(&mut session, id, seq, at, token)?;
        let [Event::MessagesChanged { messages, .. }, Event::ChatsChanged] = events.as_slice()
        else {
            return Err(Failure::State);
        };
        let message = messages.first().ok_or(Failure::State)?;
        assert_eq!(message.text, "Priya Shah");
        assert_eq!(
            message.card.as_deref(),
            Some(&CardView {
                name: "Priya Shah".into(),
                can_start: false,
                detail: Some(crate::outcome::CardDetail {
                    compact: false,
                    revision: 0,
                }),
            }),
        );
        assert!(card_claim(&session, CHAT, id)?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn card_from_another_cell_is_invalid() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let core = Core::new(
        Settings {
            data_dir: dir.path().to_owned(),
            cell: CellAddr::https(CELL),
            server: CELL.into(),
        },
        Arc::new(MemorySecrets::default()),
        Box::new(|_| {}),
    );
    let mut session = fixture().map_err(|e| format!("fixture: {e:?}"))?;
    let now = unix_millis();
    let token = ContactToken::generate(CELL);
    let events = inbound(&mut session, "home", 1, now, Some(token.text()))
        .map_err(|e| format!("receive home card: {e:?}"))?;
    let [Event::MessagesChanged { messages, .. }, Event::ChatsChanged] = events.as_slice() else {
        return Err("home card did not reach the timeline".into());
    };
    assert!(!serde_json::to_string(messages)?.contains(&token.secret));
    let claim = card_claim(&session, CHAT, "home")
        .map_err(|e| format!("read home card: {e:?}"))?
        .ok_or("home card cannot start")?;
    assert_eq!(claim.issuer, ISSUER);
    assert!(claim.token == token);
    let token = ContactToken::generate("other.test");
    inbound(&mut session, "foreign", 2, now, Some(token.text()))
        .map_err(|e| format!("receive foreign card: {e:?}"))?;
    *core.inner.session.lock().await = Some(session);
    assert_eq!(core.accept_card(CHAT, "foreign").await, Accept::Invalid);
    Ok(())
}

#[test]
fn expired_card_cannot_revive_on_replay() -> Result<(), Failure> {
    let mut session = fixture()?;
    crate::store::timer::set(session.store.conn(), CHAT, Some(2), 1, &new_id())?;
    let token = ContactToken::generate(CELL).text();
    let now = unix_millis();
    assert!(inbound(&mut session, "expired", 1, now - 3_000, Some(token.clone()))?.is_empty());
    assert!(inbound(&mut session, "expired", 2, now, Some(token))?.is_empty());
    assert!(rows::get(session.store.conn(), CHAT, "expired", now)?.is_none());
    Ok(())
}
