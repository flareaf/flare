//! The operator's enforcement, `flare-server admin` (docs/guidelines/keys.md
//! K1, K7; docs/guidelines/agents.md A4; docs/guidelines/delivery.md D9):
//! a suspended account's signatures and its agents' tokens are refused
//! with `account_suspended` and nothing is queued for its devices until the
//! suspension is lifted; a removed handle is tombstoned and held from
//! everybody for 30 days; an agent the operator revokes ends as its
//! sponsor's revocation ends it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::keylog::leaf::Kind;
use flare_server::keylog::log::SETTLE_SECS;
use flare_server::service::admin::{
    self, AdminError, remove_handle, revoke_agent, suspend, unsuspend,
};
use flare_server::store::handles::HOLD_SECS;
use flare_server::sweeper::run_once;
use support::agent::{TestAgent, pair_agent};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, welcome};
use support::keylog::{get, take_handle};
use support::server::{db, message};
use support::{TestCell, TestResponse, key_package_ref, refused};

/// How many items wait in `client`'s mailbox, read from the database.
async fn waiting(cell: &TestCell, client: &TestClient) -> i64 {
    let mailbox_id = client.mailbox_id(cell).await;
    let sql = "SELECT COUNT(*) FROM mailbox_items WHERE mailbox_id = ?1";
    db(cell)
        .query_row(sql, [mailbox_id], |row| row.get(0))
        .unwrap()
}

async fn agent_send(cell: &TestCell, group: &TestGroup, agent: &TestAgent) -> TestResponse {
    let request = Request::post(format!("/v1/groups/{}/messages", group.group_id))
        .header(header::AUTHORIZATION, format!("Bearer {}", agent.token))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    cell.send(request.body(Body::from(b"hi".to_vec())).unwrap())
        .await
}

/// `sponsor`'s group with `member` and the sponsor's agent welcomed in.
async fn group_with(
    cell: &TestCell,
    sponsor: &TestClient,
    member: &TestClient,
) -> (TestGroup, TestAgent) {
    let agent = pair_agent(cell, sponsor, 30).await;
    let mut group = TestGroup::create(cell, sponsor).await;
    let mut refs = claimed_refs(cell, member).await;
    refs.push(key_package_ref(&agent.key_packages[0], &cell.host));
    let welcomes = vec![welcome(&refs, &random_bytes(64))];
    assert_eq!(
        group.commit(cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    (group, agent)
}

#[tokio::test]
async fn a_suspended_account_is_refused_and_sent_nothing_until_lifted() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    assert_eq!(
        take_handle(&cell, &ana, "ana_s").await.status,
        StatusCode::OK
    );
    let (group, agent) = group_with(&cell, &ana, &ben).await;
    let ben_key = b64url(ben.identity.verifying_key().as_bytes());

    assert_eq!(suspend(&cell.state, "@ana_s").await.unwrap(), "suspended");
    assert_eq!(
        suspend(&cell.state, "@ana_s").await.unwrap(),
        "already suspended"
    );
    assert_eq!(suspend(&cell.state, &ben_key).await.unwrap(), "suspended");
    let listed = ana.signed(&cell, Method::GET, "/v1/devices", None).await;
    refused(&listed, StatusCode::FORBIDDEN, "account_suspended");
    let read = ben.signed(&cell, Method::GET, "/v1/mailbox?follow=false", None);
    refused(&read.await, StatusCode::FORBIDDEN, "account_suspended");
    refused(
        &agent_send(&cell, &group, &agent).await,
        StatusCode::FORBIDDEN,
        "account_suspended",
    );
    let new_device = TestClient {
        identity: ana.identity.clone(),
        ..TestClient::generate()
    };
    let body = new_device.device_body();
    let added = new_device.register(&cell, "/v1/devices", &body).await;
    refused(&added, StatusCode::FORBIDDEN, "account_suspended");
    // A member's send is still taken (it names no sender, D9), and nothing
    // of it is queued for a suspended account's device.
    let before = waiting(&cell, &ben).await;
    let sent = cell.send(message(&group, b"while suspended")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(waiting(&cell, &ben).await, before);

    assert_eq!(
        unsuspend(&cell.state, &ben_key).await.unwrap(),
        "unsuspended"
    );
    assert_eq!(
        unsuspend(&cell.state, &ben_key).await.unwrap(),
        "not suspended"
    );
    let sent = cell.send(message(&group, b"after")).await;
    assert_eq!(sent.status, StatusCode::ACCEPTED);
    assert_eq!(waiting(&cell, &ben).await, before + 1);
    let read = ben.signed(&cell, Method::GET, "/v1/mailbox?follow=false", None);
    assert_eq!(read.await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_suspension_names_an_account_this_cell_has() {
    let cell = TestCell::start().await;
    let stranger = b64url(&[3; 32]);
    let unknown = suspend(&cell.state, &stranger).await;
    assert!(matches!(unknown, Err(AdminError::NotFound(_))));
    let nobody = suspend(&cell.state, "@nobody_here").await;
    assert!(matches!(nobody, Err(AdminError::NotFound(_))));
    for wrong in ["not a key", "@No", ""] {
        let refused = suspend(&cell.state, wrong).await;
        assert!(matches!(refused, Err(AdminError::Usage(_))), "{wrong}");
    }
}

#[tokio::test]
async fn a_removed_handle_is_tombstoned_and_held_from_everybody_for_30_days() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    assert_eq!(
        take_handle(&cell, &ana, "spam_name").await.status,
        StatusCode::OK
    );

    assert_eq!(
        remove_handle(&cell.state, "@spam_name").await.unwrap(),
        "removed"
    );
    let sql = "SELECT kind FROM log_leaves ORDER BY idx DESC LIMIT 1";
    let newest: u8 = db(&cell).query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(newest, Kind::Tombstone as u8);
    cell.advance(SETTLE_SECS);
    assert_eq!(
        get(&cell, "/v1/handles/spam_name").await.status,
        StatusCode::NOT_FOUND
    );
    for client in [&ana, &ben] {
        let taken = take_handle(&cell, client, "spam_name").await;
        refused(&taken, StatusCode::CONFLICT, "handle_taken");
    }
    let again = remove_handle(&cell.state, "@spam_name").await;
    assert!(matches!(again, Err(AdminError::NotFound(_))));
    let bare = remove_handle(&cell.state, "spam_name").await;
    assert!(matches!(bare, Err(AdminError::Usage(_))));

    cell.advance(HOLD_SECS);
    run_once(&cell.state).await;
    assert_eq!(
        take_handle(&cell, &ben, "spam_name").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_agent_the_operator_revokes_ends_as_its_sponsor_would_end_it() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let ben = TestClient::new_account(&cell).await;
    let (mut group, agent) = group_with(&cell, &ana, &ben).await;
    assert_eq!(
        agent_send(&cell, &group, &agent).await.status,
        StatusCode::ACCEPTED
    );

    assert_eq!(
        revoke_agent(&cell.state, &agent.agent_id).await.unwrap(),
        "revoked"
    );
    let again = revoke_agent(&cell.state, &agent.agent_id).await;
    assert_eq!(again.unwrap(), "already revoked");
    refused(
        &agent_send(&cell, &group, &agent).await,
        StatusCode::FORBIDDEN,
        "agent_not_for_group",
    );
    let read = agent
        .client
        .signed(&cell, Method::GET, "/v1/mailbox?follow=false", None)
        .await;
    assert_eq!(read.status, StatusCode::UNAUTHORIZED);
    // The group's next commit must remove it (A4); the sponsor keeps its
    // account.
    let kept = group.commit(&cell, Vec::new(), &[]).await;
    refused(&kept, StatusCode::CONFLICT, "revoked_agent_in_group");
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    assert_eq!(
        group.remove(&cell, &[reference]).await.status,
        StatusCode::OK
    );
    let listed = ana.signed(&cell, Method::GET, "/v1/devices", None).await;
    assert_eq!(listed.status, StatusCode::OK);
    let unknown = admin::revoke_agent(&cell.state, "not-an-agent").await;
    assert!(matches!(unknown, Err(AdminError::Usage(_))));
}
