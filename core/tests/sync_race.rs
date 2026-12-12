//! Real-cell epoch races, lost answers and outbox isolation
//! (docs/guidelines/delivery.md D9, D15–D17; roadmap task 03).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/mailbox_replay.rs"]
mod mailbox_replay;
#[path = "sync_race/ordered_echo.rs"]
mod ordered_echo;
mod support;

use flare_core::Core;
use flare_core::outcome::{Accept, ConnectionState, Event, MessageState, UpdateKeys};
use flare_core::secrets::SecretStore;
use rusqlite::Connection;
use support::people::{chat_named, create_account, has_message, invite_link, make_account, send};
use support::proxy::{BlobFault, Proxy, Seen};
use support::{Cell, Device, Running, eventually};

struct Fixture {
    cell: Cell,
    proxy: Proxy,
    ana: Device,
}

impl Fixture {
    async fn start() -> (Self, Core) {
        let cell = Cell::start().await;
        let proxy = Proxy::start(cell.port).await;
        let mut addr = cell.addr.clone();
        addr.base.clone_from(&proxy.base);
        let ana = Device::new(&addr);
        let (core, _) = ana.open();
        create_account(&core, "Ana").await;
        (Self { cell, proxy, ana }, core)
    }

    async fn connect(&self, ana: &Core, name: &str) -> (String, Running, String) {
        let peer = make_account(&self.cell, name).await;
        let result = ana.accept(&invite_link(&peer.core, false).await).await;
        let Accept::Started { chat_id } = result else {
            panic!("{result:?}")
        };
        let peer_chat =
            eventually("peer sees Ana's profile", || chat_named(&peer.core, "Ana")).await;
        (chat_id, peer, peer_chat.id)
    }

    fn reset_trace(&self) {
        self.proxy.seen.lock().unwrap().clear();
    }

    fn trace(&self, prefix: &str, part: &str) -> Vec<Seen> {
        self.proxy
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.request.starts_with(prefix) && seen.request.contains(part))
            .cloned()
            .collect()
    }

    fn updates(&self) -> Vec<Seen> {
        self.trace("POST /v1/groups/", "/commits HTTP/")
    }

    fn sends(&self) -> Vec<Seen> {
        self.trace("POST /v1/groups/", "/messages HTTP/")
    }

    fn drains(&self) -> Vec<Seen> {
        self.trace("GET /v1/mailbox", "follow=false")
    }

    fn refuse(&self, prefix: &'static str, status: u16, code: &'static str) {
        self.proxy.fault(
            prefix,
            BlobFault::Refuse {
                status,
                code,
                retry_after: None,
                after_forward: false,
            },
        );
    }

    // Open only this fixture's SQLCipher store to inspect the durable queue
    // at restart boundaries or inject a local failure in one chat.
    fn store(&self) -> Connection {
        let conn = Connection::open(self.ana.dir.path().join("flare.db")).unwrap();
        let vault = self.ana.secrets.get("account").unwrap().unwrap();
        let key: String = vault[1..33]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        conn.execute_batch(&format!("PRAGMA key = \"x'{key}'\";"))
            .unwrap();
        conn
    }

    fn since(&self) -> u64 {
        self.store()
            .query_row("SELECT since_seq FROM account", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap() as u64
    }
}

fn statuses(seen: &[Seen]) -> Vec<u16> {
    seen.iter()
        .map(|seen| {
            let code = seen.status.split_whitespace().nth(1).unwrap();
            code.parse().unwrap()
        })
        .collect()
}

async fn updated(core: &Core, chat: &str) {
    assert_eq!(core.update_keys(chat).await, UpdateKeys::Queued);
    assert!(!core.sending(chat).await, "the commit settled");
}

async fn flushed(core: &Core, chat: &str) {
    eventually("the outbox is empty", || async {
        (!core.sending(chat).await).then_some(())
    })
    .await;
}

async fn received(core: &Core, chat: &str, text: &str) {
    has_message(core, chat, text, MessageState::Received).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_lost_is_rebuilt_at_the_new_epoch() {
    let (mut fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    assert_eq!(ana.update_keys("missing").await, UpdateKeys::NotFound);
    fixture.reset_trace();

    updated(&ben.core, &ben_chat).await;
    updated(&ana, &chat).await;
    let commits = fixture.updates();
    let drains = fixture.drains();
    assert_eq!(statuses(&commits), [409, 200]);
    assert_eq!(statuses(&drains), [200]);
    assert!(drains[0].signed && commits[0].at < drains[0].at && drains[0].at < commits[1].at);
    let acks = fixture.trace("POST /v1/mailbox/acks", "");
    assert!(!acks.is_empty());
    assert_eq!(statuses(&acks), vec![204; acks.len()]);
    assert!(acks.iter().all(|ack| ack.signed));

    drop(ana);
    let since = fixture.since();
    fixture.ana.addr.base =
        mailbox_replay::start(&fixture.proxy.base, &drains[0].body, since).await;
    let replay = fixture.ana.start();
    eventually("the buffered duplicate is acknowledged", || async {
        (fixture.trace("POST /v1/mailbox/acks", "").len() > acks.len()).then_some(())
    })
    .await;
    assert_eq!(fixture.since(), since, "the cursor did not rewind");
    replay.stop().await;
    fixture.ana.addr = fixture.cell.addr.clone();
    let ana = fixture.ana.start();
    send(&ana.core, &chat, "Ana can send after the race").await;
    send(&ben.core, &ben_chat, "Ben can send after the race").await;
    received(&ben.core, &ben_chat, "Ana can send after the race").await;
    received(&ana.core, &chat, "Ben can send after the race").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_change_waits_and_is_built_at_its_turn() {
    let (mut fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    drop(ana);

    let base = std::mem::replace(&mut fixture.ana.addr.base, "http://127.0.0.1:1".to_owned());
    let (ana, _) = fixture.ana.open();
    send(&ana, &chat, "before both updates").await;
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    send(&ana, &chat, "between updates").await;
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    send(&ana, &chat, "after both updates").await;
    drop(ana);
    let conn = fixture.store();
    let deferred: u32 = conn
        .query_row(
            r#"SELECT count(*) FROM outbox WHERE kind = 'commit' AND body IS NULL
            AND token IS NULL AND epoch IS NULL AND intent = '{"kind":"update"}'"#,
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(deferred, 1, "only the second update waits without bytes");
    drop(conn);

    fixture.ana.addr.base = base;
    let ana = fixture.ana.start();
    flushed(&ana.core, &chat).await;
    assert_eq!(statuses(&fixture.updates()), [200, 200]);
    let posts = fixture.trace("POST /v1/groups/", "");
    let is_commit: Vec<_> = posts[..5]
        .iter()
        .map(|seen| seen.request.ends_with("/commits HTTP/1.1"))
        .collect();
    assert_eq!(is_commit, [false, true, false, true, false]);
    for message in [
        "before both updates",
        "between updates",
        "after both updates",
    ] {
        received(&ben.core, &ben_chat, message).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_sealed_for_an_ended_epoch_is_sealed_again() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    updated(&ben.core, &ben_chat).await;
    send(&ana, &chat, "after your update").await;
    drop(ana);
    let ana = fixture.ana.start();
    received(&ben.core, &ben_chat, "after your update").await;
    has_message(&ana.core, &chat, "after your update", MessageState::Sent).await;
    let (sends, drains) = (fixture.sends(), fixture.drains());
    assert_eq!(statuses(&sends), [409, 202]);
    assert_eq!(statuses(&drains), [200]);
    assert!(drains[0].signed && sends[0].at < drains[0].at && drains[0].at < sends[1].at);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_with_a_lost_answer_keeps_the_outbox_bytes() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    updated(&ben.core, &ben_chat).await;
    *fixture.proxy.lose.lock().unwrap() = Some("GET /v1/mailbox".to_owned());
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    let (sealed, remade): (bool, u32) = fixture
        .store()
        .query_row(
            "SELECT body IS NOT NULL, remade FROM outbox WHERE failed = 0 AND kind = 'commit'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!((sealed && remade == 0) && fixture.drains()[0].lost);
    drop(ana);

    let ana = fixture.ana.start();
    flushed(&ana.core, &chat).await;
    assert_eq!(statuses(&fixture.updates()), [409, 409, 200]);
    assert_eq!(statuses(&fixture.drains()), [200, 200]);
}

#[tokio::test(flavor = "multi_thread")]
async fn terminal_races_do_not_starve_later_sends() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    let (other_chat, cy, cy_chat) = fixture.connect(&ana, "Cy").await;
    fixture.reset_trace();

    // A stuck epoch may drain five times. Later sends must still decrypt
    // at real peers even though these specific refusals are synthetic.
    for _ in 0..6 {
        fixture.refuse("POST /v1/groups/", 409, "group_moved_on");
    }
    send(&ana, &chat, "cannot be made again").await;
    send(&ana, &other_chat, "another chat keeps sending").await;
    assert_eq!(ana.update_keys(&chat).await, UpdateKeys::Queued);
    has_message(&ana, &chat, "cannot be made again", MessageState::Failed).await;
    received(&cy.core, &cy_chat, "another chat keeps sending").await;
    assert_eq!(statuses(&fixture.drains()), [200; 5]);

    fixture.reset_trace();
    for _ in 0..6 {
        fixture.refuse("POST /v1/groups/", 409, "epoch_moved_on");
    }
    updated(&ana, &chat).await;
    assert_eq!(statuses(&fixture.drains()), [200; 5]);
    // A failed commit left no pending OpenMLS state behind.
    send(&ana, &chat, "the same chat keeps sending").await;
    updated(&ana, &chat).await;
    received(&ben.core, &ben_chat, "the same chat keeps sending").await;

    let eve = make_account(&fixture.cell, "Eve").await;
    fixture.reset_trace();
    fixture.refuse("POST /v1/groups/", 409, "epoch_moved_on");
    let Accept::Started { chat_id } = ana.accept(&invite_link(&eve.core, false).await).await else {
        panic!("the local chat was opened");
    };
    assert!(!ana.sending(&chat_id).await, "Create never rebuilds");
    assert_eq!(statuses(&fixture.updates()), [409]);
    assert!(fixture.drains().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_drain_fails_its_row_then_the_next_send_recovers() {
    let (fixture, ana) = Fixture::start().await;
    let (chat, ben, ben_chat) = fixture.connect(&ana, "Ben").await;
    fixture.reset_trace();
    updated(&ben.core, &ben_chat).await;
    fixture.refuse("GET /v1/mailbox?", 422, "fixture_refusal");
    send(&ana, &chat, "drain refused").await;
    send(&ana, &chat, "next in the same chat").await;
    drop(ana);

    let ana = fixture.ana.start();
    has_message(&ana.core, &chat, "drain refused", MessageState::Failed).await;
    received(&ben.core, &ben_chat, "next in the same chat").await;
    assert_eq!(statuses(&fixture.drains()), [422, 200]);
    assert_eq!(statuses(&fixture.sends()), [409, 409, 202]);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_group_does_not_send_sealed_work_or_starve_other_chats() {
    let (mut fixture, ana) = Fixture::start().await;
    let (bad_chat, _ben, _) = fixture.connect(&ana, "Ben").await;
    let (good_chat, cy, cy_chat) = fixture.connect(&ana, "Cy").await;
    drop(ana);
    fixture.reset_trace();

    // Persist a sealed update without letting it reach the cell.
    let base = std::mem::replace(&mut fixture.ana.addr.base, "http://127.0.0.1:1".to_owned());
    let (ana, _) = fixture.ana.open();
    assert_eq!(ana.update_keys(&bad_chat).await, UpdateKeys::Queued);
    send(&ana, &bad_chat, "missing group").await;
    send(&ana, &good_chat, "still delivered").await;
    drop(ana);
    fixture.ana.addr.base = base;
    let store = fixture.store();
    store
        .execute(
            "UPDATE chats SET mls_group_id = X'00' WHERE id = ?1",
            [&bad_chat],
        )
        .unwrap();

    // A missing group fails before sending even sealed bytes. Recording
    // that failure must succeed before work for the next chat can leave.
    store
        .execute_batch(
            "CREATE TRIGGER store_unwritable BEFORE UPDATE OF failed ON outbox
         BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        )
        .unwrap();
    let ana = fixture.ana.start();
    eventually("an unusable store aborts its flush", || async {
        ana.events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, Event::Connection(ConnectionState::Offline)))
            .then_some(())
    })
    .await;
    assert!(
        fixture.updates().is_empty(),
        "a sealed update cannot go without an active group"
    );
    assert!(ana.core.sending(&good_chat).await);
    store
        .execute_batch("DROP TRIGGER store_unwritable")
        .unwrap();
    has_message(&ana.core, &bad_chat, "missing group", MessageState::Failed).await;
    received(&cy.core, &cy_chat, "still delivered").await;
    let events = ana.events.lock().unwrap();
    assert!(events.iter().any(|event| matches!(event, Event::MessagesChanged { chat_id, messages }
        if chat_id == &bad_chat && messages.iter().any(|message| message.state == MessageState::Failed)
    )));
}
