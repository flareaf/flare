//! Device-local routing references (docs/guidelines/cells.md C2, C11;
//! docs/guidelines/delivery.md D9, D15).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::GroupId;
use serde_json::json;
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, claimed_refs, token_hash, welcome};
use support::server::{TestServer, db};
use support::{TestCell, TestResponse, key_package_ref};

async fn reference(cell: &TestCell, caller: &TestClient, group: &str) -> TestResponse {
    let path = format!("/v1/groups/{group}/self-reference");
    caller.signed(cell, Method::GET, &path, None).await
}

#[tokio::test]
async fn local_devices_recover_only_their_own_unambiguous_mapping() {
    let server = TestServer::start_pair().await;
    let cell = &server.cells[0];
    let ana = TestClient::new_account(cell).await;
    let ben = TestClient::new_account(cell).await;
    let token = [13; 32];
    let creator_ref = key_package_ref(&random_bytes(64), &cell.host);
    let body = json!({"delivery_token_hash": token_hash(&token), "member_ref": creator_ref});
    let created = ana
        .signed(cell, Method::POST, "/v1/groups", Some(body))
        .await;
    assert_eq!(created.status, StatusCode::CREATED);
    let mut group = TestGroup {
        group_id: created.json()["group_id"].as_str().unwrap().to_owned(),
        epoch: 0,
        token,
    };
    let ben_refs = claimed_refs(cell, &ben).await;
    let welcome_ben = welcome(&ben_refs, &random_bytes(64));
    let committed = group.commit(cell, vec![welcome_ben], &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);

    for (device, own_ref) in [(&ana, &creator_ref), (&ben, &ben_refs[0])] {
        let response = reference(cell, device, &group.group_id).await;
        assert_eq!(response.status, StatusCode::OK, "{:?}", response.body);
        assert_eq!(response.json(), json!({"member_ref": own_ref}));
    }

    let outsider = ben.add_device(cell).await;
    let missing = GroupId::new(&cell.host).unwrap().to_string();
    let absent = reference(cell, &ben, &missing).await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(absent.json()["code"], "group");
    for (device, id) in [(&outsider, group.group_id.as_str()), (&ben, "invalid")] {
        let response = reference(cell, device, id).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);
        assert_eq!(response.json(), absent.json());
    }

    let second_refs = claimed_refs(cell, &ana).await;
    let committed = group
        .commit(cell, vec![welcome(&second_refs, &random_bytes(64))], &[])
        .await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    let ambiguous = reference(cell, &ana, &group.group_id).await;
    assert_eq!(ambiguous.status, StatusCode::NOT_FOUND);
    assert_eq!(ambiguous.json(), absent.json());

    let agent = ana.store_agent(cell, Some(cell.clock.unix() + 3_600)).await;
    let refused = reference(cell, &agent, &group.group_id).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.json()["code"], "agents_may_not");
    server.stop().await;
}

#[tokio::test]
async fn a_foreign_group_reference_lives_and_is_removed_on_the_device_home() {
    let server = TestServer::start_pair().await;
    let mut pair = server.pair_in_group().await;
    let cell = &server.cells[1];
    let group = pair.group.group_id.clone();
    let read = reference(cell, &pair.ben, &group).await;
    assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);
    assert_eq!(read.json(), json!({"member_ref": pair.ben_refs[0]}));

    let outsider = pair.ben.add_device(cell).await;
    let absent = reference(cell, &outsider, &group).await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    assert_eq!(absent.json()["code"], "group");

    let removed = pair.group.remove(&server.cells[0], &pair.ben_refs).await;
    assert_eq!(removed.status, StatusCode::OK, "{:?}", removed.body);
    server.settle().await;
    let removed = reference(cell, &pair.ben, &group).await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND);
    assert_eq!(removed.json(), absent.json());
    server.stop().await;
}

async fn created_group(cell: &TestCell, creator: &TestClient, member_ref: &str) -> String {
    let body = json!({"delivery_token_hash": token_hash(&[13; 32]), "member_ref": member_ref});
    let created = creator
        .signed(cell, Method::POST, "/v1/groups", Some(body))
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    created.json()["group_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn only_a_canonical_reference_is_answered_and_never_cached() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let legacy_ref = key_package_ref(b"legacy", &cell.host);
    let legacy = created_group(&cell, &ana, &legacy_ref).await;
    let valid_ref = key_package_ref(b"valid", &cell.host);
    let valid = created_group(&cell, &ana, &valid_ref).await;
    // A row stored before references had to be canonical.
    let writer = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let sql = "UPDATE group_members SET member_ref = ?1 WHERE group_id = ?2";
    let old = format!("x@{}", cell.host);
    writer.execute(sql, rusqlite::params![old, legacy]).unwrap();

    let refused = reference(&cell, &ana, &legacy).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert_eq!(refused.json()["code"], "group");
    let found = reference(&cell, &ana, &valid).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.json(), json!({"member_ref": valid_ref}));
    let path = format!("/v1/groups/{valid}/self-reference");
    let unsigned = cell
        .send(Request::get(&path).body(Body::empty()).unwrap())
        .await;
    assert_eq!(unsigned.status, StatusCode::UNAUTHORIZED);
    for answer in [refused, found, unsigned] {
        assert_eq!(answer.headers[header::CACHE_CONTROL], "no-store");
    }
}

#[tokio::test]
async fn an_ended_credential_reads_no_reference() {
    let cell = TestCell::start().await;
    let ana = TestClient::new_account(&cell).await;
    let member_ref = key_package_ref(b"ana", &cell.host);
    let group = created_group(&cell, &ana, &member_ref).await;
    let (device_id, mailbox): (String, i64) = db(&cell)
        .query_row(
            "SELECT device_id, mailbox_id FROM mailboxes WHERE device_id = ?1",
            [ana.id()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let now = cell.clock.unix();
    let writer = rusqlite::Connection::open(&cell.state.config.db).unwrap();
    let sql = "UPDATE devices SET not_after = ?1 WHERE device_id = ?2";
    writer
        .execute(sql, rusqlite::params![now, ana.id()])
        .unwrap();
    let store = &cell.state.store;
    let read = |at| {
        let group: GroupId = group.parse().unwrap();
        store.self_reference(group, device_id.clone(), mailbox, true, at)
    };
    assert_eq!(read(now - 1).await.unwrap(), Some(member_ref));
    assert_eq!(read(now).await.unwrap(), None);
}

#[tokio::test]
async fn the_local_lookup_is_served_by_group_and_mailbox() {
    let cell = TestCell::start().await;
    let plan: Vec<String> = db(&cell)
        .prepare(
            "EXPLAIN QUERY PLAN SELECT g.member_ref FROM group_members g \
             JOIN mailboxes m ON m.mailbox_id = g.mailbox_id \
             JOIN devices d ON d.device_id = m.device_id \
             WHERE g.group_id = ?1 AND g.mailbox_id = ?2 AND d.device_id = ?3 \
             AND d.removed_at IS NULL AND (d.not_after IS NULL OR d.not_after > ?4) \
             AND g.left_at IS NULL AND g.agent_revoked_at IS NULL LIMIT 2",
        )
        .unwrap()
        .query_map(rusqlite::params!["g@cell", 1, "d@cell", 0], |row| {
            row.get(3)
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("group_members_live_by_mailbox")),
        "{plan:?}"
    );
}
