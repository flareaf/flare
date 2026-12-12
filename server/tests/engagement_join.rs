//! Taking an engagement's seat by external commit (docs/guidelines/keys.md
//! K13; docs/guidelines/delivery.md D15, D16; docs/guidelines/cells.md C7,
//! C8, C9): the link's holder, signing as a person's device, appends one
//! commit at the room's epoch, becomes a member and spends the seat, in one
//! transaction, from its own cell or another.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use flare_server::sweeper::{self, JOBS};
use serde_json::Value;
use support::client::{TestClient, b64url, random_bytes};
use support::engagement::{Seat, decline, fetch, join, join_body, new_engagement, put_bundle};
use support::group::{TestGroup, kinds, mailbox};
use support::server::{TestServer, message};
use support::{START, TestCell, refused};

const ENDS: i64 = START + 86_400;

/// A seat in `group`, for `recipient` alone when one is given, with a
/// bundle at the group's epoch.
async fn seat_for(
    cell: &TestCell,
    sponsor: &TestClient,
    group: &TestGroup,
    recipient: Option<&TestClient>,
) -> Seat {
    let secret = b64url(&random_bytes(32));
    let mut body = new_engagement(group, &secret, ENDS);
    if let Some(recipient) = recipient {
        let key = recipient.identity.verifying_key().to_bytes();
        body["recipient"] = Value::from(b64url(&key));
    }
    let opened = sponsor.signed(cell, Method::POST, "/v1/engagements", Some(body));
    let opened = opened.await;
    assert_eq!(opened.status, StatusCode::CREATED, "{:?}", opened.body);
    let seat = Seat {
        selector: opened.json()["selector"].as_str().unwrap().to_owned(),
        host: cell.host.clone(),
        secret,
    };
    put_bundle(cell, sponsor, &seat, group.epoch, b"sealed").await;
    seat
}

/// A room of the sponsor and one other member, at epoch 1.
async fn room(cell: &TestCell) -> (TestClient, TestClient, TestGroup) {
    let sponsor = TestClient::new_account(cell).await;
    let other = TestClient::new_account(cell).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    assert_eq!(group.add(cell, &[&other]).await.status, StatusCode::OK);
    (sponsor, other, group)
}

/// The group as the joiner knows it after joining.
fn joined(group: &TestGroup, token: [u8; 32]) -> TestGroup {
    TestGroup {
        group_id: group.group_id.clone(),
        token,
        epoch: group.epoch + 1,
    }
}

#[tokio::test]
async fn a_join_adds_the_device_and_spends_the_seat() {
    let cell = TestCell::start().await;
    let (sponsor, other, group) = room(&cell).await;
    let seat = seat_for(&cell, &sponsor, &group, None).await;
    let joiner = TestClient::new_account(&cell).await;
    let (body, token) = join_body(group.epoch, &cell.host);
    let taken = join(&cell, &joiner, &seat, &body).await;
    assert_eq!(taken.status, StatusCode::CREATED, "{:?}", taken.body);
    assert_eq!(taken.json()["group_id"], group.group_id.as_str());
    assert_eq!(taken.json()["epoch"], group.epoch + 1);
    for member in [&sponsor, &other] {
        let lines = mailbox(&cell, member).await;
        let last = lines.last().unwrap();
        assert_eq!(last["kind"], "commit");
        assert_eq!(last["ciphertext"], body["commit"]);
    }
    // The joiner is sent nothing of its own join, and is a member after it.
    assert!(mailbox(&cell, &joiner).await.is_empty());
    let room = joined(&group, token);
    let sent = cell.send(message(&room, b"hello")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    let lines = mailbox(&cell, &joiner).await;
    assert_eq!(kinds(&lines), ["message"]);
    assert_eq!(lines[0]["ciphertext"], b64url(b"hello"));
    // The invite is spent: its holder and a second joiner are told so.
    refused(
        &fetch(&cell, &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    let second = TestClient::new_account(&cell).await;
    let (body, _) = join_body(group.epoch + 1, &cell.host);
    let again = join(&cell, &second, &seat, &body).await;
    refused(&again, StatusCode::GONE, "engagement_gone");
}

#[tokio::test]
async fn a_stale_epoch_leaves_the_seat_open() {
    let cell = TestCell::start().await;
    let (sponsor, _, mut group) = room(&cell).await;
    let seat = seat_for(&cell, &sponsor, &group, None).await;
    let built_at = group.epoch;
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
    let joiner = TestClient::new_account(&cell).await;
    let (body, _) = join_body(built_at, &cell.host);
    let stale = join(&cell, &joiner, &seat, &body).await;
    refused(&stale, StatusCode::CONFLICT, "stale_epoch");
    assert_eq!(fetch(&cell, &seat).await.status, StatusCode::OK);
    let (body, _) = join_body(group.epoch, &cell.host);
    let taken = join(&cell, &joiner, &seat, &body).await;
    assert_eq!(taken.status, StatusCode::CREATED, "{:?}", taken.body);
}

#[tokio::test]
async fn a_seat_for_one_account_refuses_another() {
    let cell = TestCell::start().await;
    let (sponsor, _, group) = room(&cell).await;
    let sara = TestClient::new_account(&cell).await;
    let seat = seat_for(&cell, &sponsor, &group, Some(&sara)).await;
    let someone = TestClient::new_account(&cell).await;
    let (body, _) = join_body(group.epoch, &cell.host);
    let refused_join = join(&cell, &someone, &seat, &body).await;
    refused(&refused_join, StatusCode::FORBIDDEN, "not_recipient");
    let taken = join(&cell, &sara, &seat, &body).await;
    assert_eq!(taken.status, StatusCode::CREATED, "{:?}", taken.body);
}

#[tokio::test]
async fn an_agent_cannot_take_a_seat() {
    let cell = TestCell::start().await;
    let (sponsor, _, group) = room(&cell).await;
    let seat = seat_for(&cell, &sponsor, &group, None).await;
    let person = TestClient::new_account(&cell).await;
    let agent = person.store_agent(&cell, Some(ENDS)).await;
    let (body, _) = join_body(group.epoch, &cell.host);
    let refused_join = join(&cell, &agent, &seat, &body).await;
    refused(&refused_join, StatusCode::FORBIDDEN, "agents_may_not");
    assert_eq!(fetch(&cell, &seat).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_declined_or_ended_seat_cannot_be_taken() {
    let cell = TestCell::start().await;
    let (sponsor, _, group) = room(&cell).await;
    let joiner = TestClient::new_account(&cell).await;
    let (body, _) = join_body(group.epoch, &cell.host);

    let declined = seat_for(&cell, &sponsor, &group, None).await;
    assert_eq!(
        decline(&cell, &declined).await.status,
        StatusCode::NO_CONTENT
    );
    let after = join(&cell, &joiner, &declined, &body).await;
    refused(&after, StatusCode::GONE, "engagement_gone");

    let ended = seat_for(&cell, &sponsor, &group, None).await;
    cell.advance(ENDS - START);
    let before_sweep = join(&cell, &joiner, &ended, &body).await;
    refused(&before_sweep, StatusCode::GONE, "engagement_gone");
    let jobs: Vec<_> = JOBS
        .iter()
        .copied()
        .filter(|(name, _)| *name == "engagements")
        .collect();
    sweeper::run_jobs(&cell.state, &jobs).await;
    let after_sweep = join(&cell, &joiner, &ended, &body).await;
    refused(&after_sweep, StatusCode::GONE, "engagement_gone");
}

#[tokio::test]
async fn a_reference_on_another_cell_is_refused() {
    let cell = TestCell::start().await;
    let (sponsor, _, group) = room(&cell).await;
    let seat = seat_for(&cell, &sponsor, &group, None).await;
    let joiner = TestClient::new_account(&cell).await;
    let (body, _) = join_body(group.epoch, "elsewhere.test");
    let elsewhere = join(&cell, &joiner, &seat, &body).await;
    refused(&elsewhere, StatusCode::UNPROCESSABLE_ENTITY, "member_ref");
    assert_eq!(fetch(&cell, &seat).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_joiner_on_another_cell_takes_the_seat_through_its_own() {
    let server = TestServer::start_pair().await;
    let home = &server.cells[0];
    let (sponsor, _, group) = room(home).await;
    let seat = seat_for(home, &sponsor, &group, None).await;
    let joiner = TestClient::new_account(&server.cells[1]).await;
    let fetched = fetch(&server.cells[1], &seat).await;
    assert_eq!(fetched.status, StatusCode::OK);
    let (body, token) = join_body(group.epoch, &server.cells[1].host);
    let taken = join(&server.cells[1], &joiner, &seat, &body).await;
    assert_eq!(taken.status, StatusCode::CREATED, "{:?}", taken.body);
    assert_eq!(taken.json()["epoch"], group.epoch + 1);
    let last = mailbox(home, &sponsor).await;
    assert_eq!(last.last().unwrap()["kind"], "commit");
    // What the room sends next reaches the joiner on its own cell.
    let room = joined(&group, token);
    let sent = home.send(message(&room, b"welcome aboard")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    server.settle().await;
    let lines = mailbox(&server.cells[1], &joiner).await;
    assert_eq!(kinds(&lines), ["message"]);
    assert_eq!(lines[0]["ciphertext"], b64url(b"welcome aboard"));
    refused(
        &fetch(&server.cells[1], &seat).await,
        StatusCode::GONE,
        "engagement_gone",
    );
    server.stop().await;
}
