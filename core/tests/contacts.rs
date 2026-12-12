//! Contacts and reach tokens against a real cell (roadmap decision 25;
//! docs/guidelines/envelopes.md E2, E3; docs/guidelines/keys.md K3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use ed25519_dalek::SigningKey;
use flare_core::net::{Body, Client, NetError, Signer};
use flare_core::outcome::{
    Accept, Chats, ConnectionState, Contact, ContactChange, ContactResult, Contacts, Event,
};
use flare_core::secrets::SecretStore;
use flare_core::tokens::ContactToken;
use flare_core::{Core, member_id};
use reqwest::Method;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use support::people::{connect, create_account, invite_link, make_account};
use support::proxy::{BlobFault, Proxy};
use support::{Cell, Device, eventually};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};

fn vault(device: &Device) -> zeroize::Zeroizing<Vec<u8>> {
    zeroize::Zeroizing::new(device.secrets.get("account").unwrap().unwrap())
}

fn store(device: &Device) -> Connection {
    let conn = Connection::open(device.dir.path().join("flare.db")).unwrap();
    let bytes = vault(device);
    let key: String = bytes[1..33]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    conn.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
        .unwrap();
    conn
}

fn received(device: &Device) -> Option<String> {
    store(device)
        .query_row("SELECT reach FROM contacts", [], |row| row.get(0))
        .unwrap()
}

fn pending(device: &Device) -> Option<Value> {
    let json: Option<String> = store(device)
        .query_row("SELECT reach_pending FROM contacts", [], |row| row.get(0))
        .unwrap();
    json.map(|json| serde_json::from_str(&json).unwrap())
}

async fn claim(client: &Client, token: &str) -> Result<String, NetError> {
    #[derive(serde::Deserialize)]
    struct Claimed {
        identity_key: String,
        key_packages: Vec<String>,
    }
    let result: Claimed = client
        .bearer(Method::POST, "/v1/key-packages/claim", token, None, &[])
        .await?
        .json()?;
    assert!(!result.key_packages.is_empty());
    Ok(result.identity_key)
}

async fn assert_revoked(client: &Client, token: &str) {
    assert!(
        claim(client, token)
            .await
            .unwrap_err()
            .is(401, "contact_token")
    );
}

fn identity(device: &Device) -> [u8; 32] {
    let bytes = vault(device);
    SigningKey::from_bytes(bytes[33..65].try_into().unwrap())
        .verifying_key()
        .to_bytes()
}

async fn contact_named(core: &Core, name: &str) -> Contact {
    eventually(
        "both a profile name and reach arrive in the contact",
        || async {
            match core.contacts().await {
                Contacts::Ok { mut contacts } if contacts.len() == 1 => contacts
                    .pop()
                    .filter(|contact| contact.name.as_deref() == Some(name) && contact.reachable),
                _ => None,
            }
        },
    )
    .await
}

async fn people(cell: &Cell) -> (Device, Device) {
    let ann = Device::new(&cell.addr);
    let ben = Device::new(&cell.addr);
    create_account(&ann.open().0, "Ann").await;
    create_account(&ben.open().0, "Ben").await;
    (ann, ben)
}

#[tokio::test]
async fn a_new_chat_gives_each_side_a_reach_token() {
    let cell = Cell::start().await;
    let (ann, ben) = people(&cell).await;
    let (a, b) = (ann.start(), ben.start());
    let (a_chat, b_chat) = connect(&a, &b).await;
    let ben_contact = contact_named(&a.core, "Ben").await;
    let ann_contact = contact_named(&b.core, "Ann").await;
    assert_eq!(ben_contact.id, member_id(&identity(&ben)));
    assert_eq!(ann_contact.id, member_id(&identity(&ann)));
    assert_eq!(ben_contact.chat_id.as_deref(), Some(a_chat.as_str()));
    assert_eq!(ann_contact.chat_id.as_deref(), Some(b_chat.as_str()));

    a.stop().await;
    let restart = ann.start();
    assert_eq!(contact_named(&restart.core, "Ben").await, ben_contact);
}

#[tokio::test]
async fn blocking_deletes_the_token_and_unblocking_mints_again() {
    let cell = Cell::start().await;
    let (ann, ben) = people(&cell).await;
    let (a, b) = (ann.start(), ben.start());
    connect(&a, &b).await;
    let ben_contact = contact_named(&a.core, "Ben").await;
    contact_named(&b.core, "Ann").await;
    let client = Client::new(cell.addr.clone()).unwrap();
    let original = received(&ben).unwrap();
    let ann_identity = flare_core::codec::b64url(&identity(&ann));
    assert_eq!(claim(&client, &original).await.unwrap(), ann_identity);
    invite_link(&a.core, true).await;
    assert_eq!(claim(&client, &original).await.unwrap(), ann_identity);

    assert_eq!(
        a.core.block_contact(&ben_contact.id).await,
        ContactChange::Done
    );
    assert!(matches!(
        a.core.contact(&ben_contact.id).await,
        ContactResult::Ok { contact } if contact.blocked
    ));
    assert_revoked(&client, &original).await;

    assert_eq!(a.core.connection().state, ConnectionState::Online);
    a.events.lock().unwrap().clear();
    assert_eq!(
        a.core.unblock_contact(&ben_contact.id).await,
        ContactChange::Done
    );
    let new = eventually("Ben receives a different token from Ann", || async {
        received(&ben).filter(|token| token != &original)
    })
    .await;
    assert_eq!(claim(&client, &new).await.unwrap(), ann_identity);
    assert!(!a.events.lock().unwrap().iter().any(|event| matches!(
        event,
        Event::Connection(ConnectionState::Connecting | ConnectionState::Offline)
    )));

    assert_eq!(
        a.core.remove_contact(&ben_contact.id).await,
        ContactChange::Done
    );
    assert_eq!(
        a.core.contact(&ben_contact.id).await,
        ContactResult::NotFound
    );
    assert!(received(&ann).is_none());
    assert_revoked(&client, &new).await;
}

#[tokio::test]
async fn accepting_an_invite_replaces_a_dead_one_to_one_on_both_sides() {
    let cell = Cell::start().await;
    let (ann, ben) = people(&cell).await;
    let (a, b) = (ann.start(), ben.start());
    let (old_a, old_b) = connect(&a, &b).await;
    let before_a = contact_named(&a.core, "Ben").await;
    let before_b = contact_named(&b.core, "Ann").await;
    a.stop().await;
    b.stop().await;
    for device in [&ann, &ben] {
        store(device)
            .execute("UPDATE chats SET state = 'removed'", [])
            .unwrap();
    }

    let (a, b) = (ann.start(), ben.start());
    let Accept::Started { chat_id: new_a } =
        a.core.accept(&invite_link(&b.core, false).await).await
    else {
        panic!("accept must start a chat, not return the dead one");
    };
    assert_ne!(new_a, old_a);
    let current_a = contact_named(&a.core, "Ben").await;
    let current_b = eventually("Ben replaces the old chat with Ann", || async {
        match b.core.contact(&before_b.id).await {
            ContactResult::Ok { contact } if contact.chat_id.as_deref() != Some(old_b.as_str()) => {
                Some(contact)
            }
            _ => None,
        }
    })
    .await;
    assert_eq!(current_a.id, before_a.id);
    assert_eq!(current_a.chat_id.as_deref(), Some(new_a.as_str()));
    assert_ne!(current_b.chat_id.as_deref(), Some(old_b.as_str()));
    for (core, contact) in [(&a.core, current_a), (&b.core, current_b)] {
        let Chats::Ok { chats } = core.chats().await else {
            panic!("could not list chats");
        };
        assert_eq!(chats.len(), 1);
        assert_eq!(Some(chats[0].id.as_str()), contact.chat_id.as_deref());
    }
}

async fn via_proxy(cell: &Cell) -> (Proxy, Device, Core) {
    let proxy = Proxy::start(cell.port).await;
    let mut addr = cell.addr.clone();
    addr.base = streaming_proxy(cell.port, &proxy.base).await;
    let ann = Device::new(&addr);
    let core = ann.open().0;
    create_account(&core, "Ann").await;
    (proxy, ann, core)
}

/// The fault proxy collects a whole response; pass the followed mailbox
/// straight to the cell so receiving and outbox wakes still work.
async fn streaming_proxy(cell_port: u16, fault_base: &str) -> String {
    let faults: std::net::SocketAddr = fault_base.strip_prefix("http://").unwrap().parse().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(relay(stream, cell_port, faults));
        }
    });
    base
}

async fn relay(
    stream: TcpStream,
    cell_port: u16,
    faults: std::net::SocketAddr,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let followed = line.starts_with("GET /v1/mailbox") && !line.contains("follow=false");
    let target = if followed {
        std::net::SocketAddr::from(([127, 0, 0, 1], cell_port))
    } else {
        faults
    };
    let mut upstream = TcpStream::connect(target).await?;
    upstream.write_all(line.as_bytes()).await?;
    copy_bidirectional(&mut stream, &mut upstream).await?;
    Ok(())
}

const REGISTER: &str = "PUT /v1/contact-reach/";

#[tokio::test]
async fn a_lost_f1_migration_reply_recovers_the_same_selector_on_restart() {
    let cell = Cell::start().await;
    let (proxy, ann, a) = via_proxy(&cell).await;
    let ben = Device::new(&cell.addr);
    let b = ben.start();
    create_account(&b.core, "Ben").await;
    let client = Client::new(cell.addr.clone()).unwrap();
    let ann_identity = flare_core::codec::b64url(&identity(&ann));

    // The F1 POST took effect, but the old app did not durably see its reply.
    let old = ContactToken::generate(&cell.addr.host);
    let key = SigningKey::from_bytes(vault(&ann)[65..97].try_into().unwrap());
    let db = store(&ann);
    let keyid: String = db
        .query_row("SELECT device_id FROM account", [], |row| row.get(0))
        .unwrap();
    let body = json!({"selector": old.selector, "secret_hash": old.secret_hash(), "uses": "many"});
    let signer = Signer {
        key: &key,
        keyid: &keyid,
    };
    assert_eq!(
        client
            .signed(
                &signer,
                Method::POST,
                "/v1/contact-tokens",
                Some(Body::json(&body).unwrap()),
                &[],
            )
            .await
            .unwrap()
            .status,
        201
    );
    let peer = identity(&ben);
    db.execute(
        "INSERT INTO contacts (id, identity, mine_selector, mine_secret, created_at)
         VALUES (?1, ?2, ?3, ?4, 0)",
        params![member_id(&peer), peer.as_slice(), old.selector, old.secret],
    )
    .unwrap();
    assert_eq!(claim(&client, &old.text()).await.unwrap(), ann_identity);

    *proxy.lose.lock().unwrap() = Some(REGISTER.into());
    assert!(matches!(
        a.accept(&invite_link(&b.core, false).await).await,
        Accept::Started { .. }
    ));
    let pending = pending(&ann).unwrap();
    let recorded: String = db
        .query_row("SELECT mine_selector FROM contacts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(recorded, old.selector);
    let selector = pending["selector"].as_str().unwrap();
    assert_eq!(pending["generation"], 0);
    assert_revoked(&client, &old.text()).await;
    drop(a);

    let _restart = ann.start();
    contact_named(&b.core, "Ann").await;
    let current = received(&ben).unwrap();
    assert_eq!(ContactToken::parse(&current).unwrap().selector, selector);
    assert_eq!(claim(&client, &current).await.unwrap(), ann_identity);
    let seen = proxy.seen.lock().unwrap();
    let puts: Vec<_> = seen
        .iter()
        .filter(|seen| seen.request.starts_with(REGISTER))
        .map(|seen| (seen.lost, seen.status.contains(" 200 ")))
        .collect();
    assert_eq!(puts, [(true, true), (false, true)]);
}

#[tokio::test]
async fn a_definitive_collision_gets_a_fresh_selector_and_rate_limits_survive_wakes() {
    let cell = Cell::start().await;
    let (proxy, ann, a) = via_proxy(&cell).await;
    let b = make_account(&cell, "Ben").await;
    for (status, code, retry_after) in [
        (409, "selector_taken", None),
        (429, "rate_limited", Some(2)),
    ] {
        proxy.fault(
            REGISTER,
            BlobFault::Refuse {
                status,
                code,
                retry_after,
                after_forward: false,
            },
        );
    }
    assert!(matches!(
        a.accept(&invite_link(&b.core, false).await).await,
        Accept::Started { .. }
    ));
    let Contacts::Ok { contacts } = a.contacts().await else {
        panic!("expected one contact");
    };
    let id = &contacts[0].id;
    let pending = pending(&ann).unwrap();
    let selector = pending["selector"].as_str().unwrap();
    assert_eq!(a.block_contact(id).await, ContactChange::RateLimited);
    let work = a.clone();
    let runner = tokio::spawn(async move { work.run().await });
    for _ in 0..3 {
        assert_eq!(a.unblock_contact(id).await, ContactChange::RateLimited);
        tokio::task::yield_now().await;
    }
    contact_named(&b.core, "Ann").await;
    let seen = proxy.seen.lock().unwrap();
    let edits: Vec<_> = seen
        .iter()
        .filter(|seen| seen.request.starts_with(REGISTER))
        .collect();
    let statuses: Vec<_> = edits
        .iter()
        .map(|seen| seen.status.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(statuses, ["409", "429", "200"]);
    assert!(edits[2].at.duration_since(edits[1].at) >= Duration::from_secs(2));
    let first: Value = serde_json::from_slice(edits[0].reach_body.as_ref().unwrap()).unwrap();
    assert_ne!(first["selector"], selector);
    assert_eq!(edits[1].reach_body, edits[2].reach_body);
    let accepted: Value = serde_json::from_str(&edits[2].body).unwrap();
    assert_eq!(accepted["selector"], selector);
    runner.abort();
}
