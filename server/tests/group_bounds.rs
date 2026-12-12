//! Bounds on a group (docs/guidelines/delivery.md D17, D20;
//! ARCHITECTURE.md §5): it has 1000 members at most, its commits have a
//! rate, its sends and commits a byte budget, a send's answer is kept a
//! day, and a group nobody is left in is deleted.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::store::groups::MAX_MEMBERS;
use flare_server::sweeper;
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::{TestCell, TestResponse, key_package_ref};

const DAY: i64 = 86_400;

/// A message of these bytes as a member sends it.
async fn send_bytes(cell: &TestCell, group: &TestGroup, key: &str, bytes: Vec<u8>) -> TestResponse {
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {}", group.bearer()))
        .header("idempotency-key", key);
    cell.send(request.body(Body::from(bytes)).unwrap()).await
}

/// A short message as a member sends it.
async fn send(cell: &TestCell, group: &TestGroup, key: &str) -> TestResponse {
    send_bytes(cell, group, key, b"message".to_vec()).await
}

/// How many rows, or groups, one sweep's `job` deleted.
async fn swept(cell: &TestCell, job: &str) -> u64 {
    let results = sweeper::run_once(&cell.state).await;
    let found = results.into_iter().find(|(name, _)| *name == job);
    found.unwrap().1.unwrap()
}

/// How many rows one sweep's `idempotency` job deleted.
async fn forgotten(cell: &TestCell) -> u64 {
    swept(cell, "idempotency").await
}

/// What `sql` counts for the group, read straight from the database.
fn count(cell: &TestCell, sql: &str, group: &TestGroup) -> i64 {
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    conn.query_row(sql, [&group.group_id], |row| row.get(0))
        .unwrap()
}

/// Makes the group hold `n` members more, straight in the database: what
/// is tested is the count, and a thousand claims would only be slow.
fn add_rows(cell: &TestCell, group: &TestGroup, mailbox_id: i64, n: i64) {
    let mut conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let tx = conn.transaction().unwrap();
    let sql = "INSERT INTO group_members (group_id, member_ref, mailbox_id) VALUES (?1, ?2, ?3)";
    for i in 0..n {
        let member_ref = format!("filler{i}@cell.test");
        let row = rusqlite::params![group.group_id, member_ref, mailbox_id];
        tx.execute(sql, row).unwrap();
    }
    tx.commit().unwrap();
}

#[tokio::test]
async fn a_group_has_a_thousand_members_at_most() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    let mailbox_id = creator.mailbox_id(&cell).await;
    // The creator and the rows: one short of full.
    add_rows(&cell, &group, mailbox_id, MAX_MEMBERS - 2);
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    let refs_ana = claimed_refs(&cell, &ana).await;
    let refs_ben = claimed_refs(&cell, &ben).await;
    let both: Vec<String> = refs_ana.iter().chain(&refs_ben).cloned().collect();
    let refused = group.commit(&cell, vec![welcome(&both, b"two")], &[]).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(refused.json()["detail"], "group is full");
    assert_eq!(group.epoch, 0);
    assert!(mailbox(&cell, &ana).await.is_empty());
    // One fits, and then one in and one out in the same commit.
    let added = group
        .commit(&cell, vec![welcome(&refs_ana, b"one")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    let swapped = group
        .commit(&cell, vec![welcome(&refs_ben, b"swap")], &refs_ana)
        .await;
    assert_eq!(swapped.status, StatusCode::OK);
    assert_eq!(kinds(&mailbox(&cell, &ben).await), ["welcome"]);
}

#[tokio::test]
async fn commits_are_limited_per_group() {
    let cell = TestCell::start_limited().await;
    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    for _ in 0..20 {
        let done = group.commit(&cell, Vec::new(), &[]).await;
        assert_eq!(done.status, StatusCode::OK);
    }
    let refused = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(group.epoch, 20);
    // Messages have their own rate, and another group its own bucket.
    assert_eq!(
        send(&cell, &group, "key").await.status,
        StatusCode::ACCEPTED
    );
    let mut other = TestGroup::create(&cell, &creator).await;
    let done = other.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(done.status, StatusCode::OK);
    // A token that proves nothing is refused as before and takes nothing.
    let stranger = TestGroup {
        token: [9; 32],
        ..other.clone()
    };
    let unproven = stranger.clone().commit(&cell, Vec::new(), &[]).await;
    assert_eq!(unproven.status, StatusCode::UNAUTHORIZED);
    // Two an hour come back: one more after half an hour.
    cell.advance(30 * 60);
    let done = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(done.status, StatusCode::OK);
}

#[tokio::test]
async fn a_sends_answer_is_kept_a_day() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let group = TestGroup::create(&cell, &creator).await;
    assert_eq!(
        send(&cell, &group, "once").await.status,
        StatusCode::ACCEPTED
    );
    cell.advance(DAY);
    // A day on, a retry is still delivered once.
    assert_eq!(forgotten(&cell).await, 0);
    assert_eq!(
        send(&cell, &group, "once").await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(kinds(&mailbox(&cell, &creator).await), ["message"]);
    cell.advance(1);
    assert_eq!(forgotten(&cell).await, 1);
    // After that the key is new again: the copy goes out, and the client
    // drops it.
    assert_eq!(
        send(&cell, &group, "once").await.status,
        StatusCode::ACCEPTED
    );
    let both = ["message", "message"];
    assert_eq!(kinds(&mailbox(&cell, &creator).await), both);
}

#[tokio::test]
async fn a_groups_sends_and_commits_share_a_byte_budget() {
    let cell = TestCell::start_limited().await;
    let creator = TestClient::new_account(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    let largest = vec![7u8; cell.state.config.max_message_bytes];
    // Of the 16 MiB a group has at once, sends leave 2 MiB: fifty-six of
    // 256 KiB.
    for sent in 0..56 {
        let key = format!("key-{sent}");
        let response = send_bytes(&cell, &group, &key, largest.clone()).await;
        assert_eq!(response.status, StatusCode::ACCEPTED);
    }
    // Sends have tokens of their own left; the bytes have none for a send.
    let over = send_bytes(&cell, &group, "one-more", largest.clone()).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    // What sends leave is for commits. One the store refuses has been
    // written and rolled back, and keeps what it was charged: a second of
    // a mebibyte no longer fits, and a small one does.
    let mebibyte = |group: &TestGroup, welcomes: Vec<serde_json::Value>| {
        let (mut body, _) = group.commit_body(welcomes, &[]);
        body["commit"] = serde_json::json!(b64url(&vec![1u8; 1 << 20]));
        body
    };
    let unknown = key_package_ref(&random_bytes(64), &cell.host);
    let refused = mebibyte(&group, vec![welcome(&[unknown], b"w")]);
    let refused = cell.send(group.commit_request("refused", &refused)).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    let over = mebibyte(&group, Vec::new());
    let over = cell.send(group.commit_request("over", &over)).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS);
    let small = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(small.status, StatusCode::OK);
    // Another group has its own budget.
    let other = TestGroup::create(&cell, &creator).await;
    let elsewhere = send_bytes(&cell, &other, "key", largest.clone()).await;
    assert_eq!(elsewhere.status, StatusCode::ACCEPTED);
    // 32 MiB an hour, about 9 KiB a second: three minutes give the reserve
    // back and a send's worth above it.
    cell.advance(180);
    let later = send_bytes(&cell, &group, "later", largest).await;
    assert_eq!(later.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_group_nobody_is_left_in_is_deleted() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let laptop = creator.add_device(&cell).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    let mut kept = TestGroup::create(&cell, &laptop).await;
    assert_eq!(
        send(&cell, &group, "key").await.status,
        StatusCode::ACCEPTED
    );
    let committed = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(committed.status, StatusCode::OK);
    let answers = "SELECT COUNT(*) FROM idempotency \
                   WHERE scope IN ('commit:' || ?1, 'send:' || ?1)";
    let members = "SELECT COUNT(*) FROM group_members WHERE group_id = ?1";
    assert_eq!(count(&cell, answers, &group), 2);
    assert_eq!(swept(&cell, "groups").await, 0);

    // Its only member device is removed. For the mailbox's 30 days the
    // group stays; then the sweep deletes it, with its members and the
    // answers it kept, and its token is a stranger's.
    let path = format!("/v1/devices/{}", creator.id());
    let removed = laptop.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    cell.advance(30 * DAY - 1);
    assert_eq!(swept(&cell, "groups").await, 0);
    cell.advance(1);
    assert_eq!(swept(&cell, "groups").await, 1);
    assert_eq!(swept(&cell, "groups").await, 0);
    assert_eq!(count(&cell, answers, &group), 0);
    assert_eq!(count(&cell, members, &group), 0);
    let after = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);

    // A group with a live member stays, however quiet.
    cell.advance(400 * DAY);
    assert_eq!(swept(&cell, "groups").await, 0);
    let quiet = kept.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(quiet.status, StatusCode::OK);
}

#[tokio::test]
async fn an_agent_whose_credential_ended_keeps_no_group() {
    let cell = TestCell::start().await;
    let creator = TestClient::new_account(&cell).await;
    let laptop = creator.add_device(&cell).await;
    let ends = cell.clock.unix() + DAY;
    let agent = creator.store_agent(&cell, Some(ends)).await;
    let mut group = TestGroup::create(&cell, &creator).await;
    // The agent's package, claimed: what a pairing stores (task 13).
    let reference = key_package_ref(&random_bytes(64), &cell.host);
    let conn = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let sql = "INSERT INTO key_packages (ref, device_id, bytes, claimed_at) \
               VALUES (?1, ?2, x'', 1)";
    conn.execute(sql, rusqlite::params![reference, agent.id()])
        .unwrap();
    let added = group
        .commit(&cell, vec![welcome(&[reference], b"w")], &[])
        .await;
    assert_eq!(added.status, StatusCode::OK);
    let path = format!("/v1/devices/{}", creator.id());
    let removed = laptop.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    // The agent keeps it until its credential has been over for 30 days.
    cell.advance(DAY + 30 * DAY - 1);
    assert_eq!(swept(&cell, "groups").await, 0);
    cell.advance(1);
    assert_eq!(swept(&cell, "groups").await, 1);
}
