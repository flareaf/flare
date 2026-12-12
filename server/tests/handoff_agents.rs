//! An agent in a group homed on another cell (docs/guidelines/agents.md A1,
//! A4, A6; cells.md C8, C9): its token is checked on its own cell, which
//! states the agent and its references; the group's home checks them
//! against its own rows. Its sponsor is homed on `cells[0]`, where the
//! agent lives; the group is homed on `cells[1]`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use flare_server::address::AgentId;
use serde_json::Value;
use support::agent::{TestAgent, pair_agent};
use support::client::{TestClient, b64url, random_bytes};
use support::group::{TestGroup, claimed_refs, kinds, mailbox, welcome};
use support::logs::capture;
use support::server::{HOSTS, TestServer, member_row};
use support::{TestCell, TestResponse, key_package_ref};

/// The server, the sponsor, its agent, the group's creator on `cells[1]`
/// and the group, which a commit on `cells[1]` welcomed the agent into
/// when `welcomed`, settled; and the agent's reference.
struct Setup {
    server: TestServer,
    sponsor: TestClient,
    agent: TestAgent,
    carl: TestClient,
    group: TestGroup,
    agent_ref: String,
}

async fn setup(welcomed: bool) -> Setup {
    let server = TestServer::start_pair().await;
    let sponsor = TestClient::new_account(&server.cells[0]).await;
    let agent = pair_agent(&server.cells[0], &sponsor, 7).await;
    let carl = TestClient::new_account(&server.cells[1]).await;
    let mut group = TestGroup::create(&server.cells[1], &carl).await;
    let agent_ref = key_package_ref(&agent.key_packages[0], HOSTS[0]);
    if welcomed {
        let welcomes = vec![welcome(std::slice::from_ref(&agent_ref), b"w")];
        let committed = group.commit(&server.cells[1], welcomes, &[]).await;
        assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
        server.settle().await;
    }
    Setup {
        server,
        sponsor,
        agent,
        carl,
        group,
        agent_ref,
    }
}

fn send_request(group_id: &str, token: &str, bytes: &[u8]) -> Request<Body> {
    let request = Request::post(format!("/v1/groups/{group_id}/messages"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)));
    request.body(Body::from(bytes.to_vec())).unwrap()
}

/// The agent's send through its own cell.
async fn agent_sends(setup: &Setup, bytes: &[u8]) -> TestResponse {
    let request = send_request(&setup.group.group_id, &setup.agent.token, bytes);
    setup.server.cells[0].send(request).await
}

fn messages(lines: &[Value]) -> Vec<&str> {
    let found = lines.iter().filter(|line| line["kind"] == "message");
    found
        .map(|line| line["ciphertext"].as_str().unwrap())
        .collect()
}

/// Whether any captured request line was one a peer forwarded.
fn forwarded(text: &str) -> bool {
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .any(|line| line["message"] == "request" && line.get("forwarded_id").is_some())
}

/// How many captured request lines answered 403.
fn refused_lines(text: &str) -> usize {
    let lines = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    lines
        .filter(|line| line["message"] == "request" && line["status"] == 403)
        .count()
}

#[tokio::test]
async fn an_agent_sends_into_a_group_homed_on_another_cell() {
    let setup = setup(true).await;
    let sent = agent_sends(&setup, b"from the agent").await;
    assert_eq!(sent.status, StatusCode::ACCEPTED, "{:?}", sent.body);
    setup.server.settle().await;
    let expected = [b64url(b"from the agent")];
    let carl = mailbox(&setup.server.cells[1], &setup.carl).await;
    assert_eq!(messages(&carl), expected);
    let own = mailbox(&setup.server.cells[0], &setup.agent.client).await;
    assert_eq!(messages(&own), expected);
    setup.server.stop().await;
}

#[tokio::test]
async fn an_agent_uploads_and_reads_in_a_group_homed_on_another_cell() {
    let setup = setup(true).await;
    let via = &setup.server.cells[0];
    let bytes = random_bytes(64);
    let start = Request::post("/v1/blobs")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", setup.agent.token),
        )
        .header("flare-group", &setup.group.group_id)
        .header("upload-length", bytes.len().to_string())
        .header("upload-complete", "?0");
    let started = via.send(start.body(Body::empty()).unwrap()).await;
    assert_eq!(started.status, StatusCode::CREATED, "{:?}", started.body);
    let upload = started.json();
    let upload_id = upload["upload_id"].as_str().unwrap();
    let blob_id = upload["blob_id"].as_str().unwrap();
    assert!(upload_id.ends_with(HOSTS[1]) && blob_id.ends_with(HOSTS[1]));
    let piece = Request::patch(format!("/v1/uploads/{upload_id}"))
        .header("upload-offset", "0")
        .header(header::CONTENT_TYPE, "application/partial-upload");
    let patched = via
        .send(piece.body(Body::from(bytes.clone())).unwrap())
        .await;
    assert_eq!(patched.status, StatusCode::NO_CONTENT, "{:?}", patched.body);
    let read = Request::get(format!("/v1/blobs/{blob_id}"))
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", setup.agent.token),
        )
        .header("flare-group", &setup.group.group_id);
    let read = via.send(read.body(Body::empty()).unwrap()).await;
    assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);
    assert_eq!(read.body.as_ref(), bytes.as_slice());
    setup.server.stop().await;
}

#[tokio::test]
async fn an_agent_a_commit_removed_is_refused_by_the_groups_home() {
    let mut setup = setup(true).await;
    let home = &setup.server.cells[1];
    let removed = setup.group.remove(home, &[setup.agent_ref.clone()]).await;
    assert_eq!(removed.status, StatusCode::OK);
    // Before the `left` reaches the agent's cell: the home says no.
    let refused = agent_sends(&setup, b"after").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refused.json()["detail"],
        "agent token not valid for this group"
    );
    let carl = mailbox(&setup.server.cells[1], &setup.carl).await;
    assert!(messages(&carl).is_empty());
    setup.server.stop().await;
}

#[tokio::test]
async fn a_revoked_agent_blocks_commits_on_the_groups_home() {
    let mut setup = setup(true).await;
    let path = format!("/v1/agents/{}", setup.agent.agent_id);
    let own = &setup.server.cells[0];
    let revoked = setup.sponsor.signed(own, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    setup.server.settle().await;
    let home = &setup.server.cells[1];
    let row = member_row(home, &setup.group.group_id, &setup.agent_ref).unwrap();
    assert!(row.3.is_some());
    let kept = setup.group.commit(home, Vec::new(), &[]).await;
    assert_eq!(kept.status, StatusCode::CONFLICT);
    assert_eq!(kept.json()["detail"], "remove the revoked agent");
    let removed = setup.group.remove(home, &[setup.agent_ref.clone()]).await;
    assert_eq!(removed.status, StatusCode::OK);
    setup.server.stop().await;
}

#[tokio::test]
async fn an_agent_no_welcome_reached_is_refused_on_its_own_cell() {
    let (lines, _guard) = capture();
    let setup = setup(false).await;
    tracing::callsite::rebuild_interest_cache();
    let refused = agent_sends(&setup, b"stranger").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // A revoked agent is refused there too, by its token's own check.
    let path = format!("/v1/agents/{}", setup.agent.agent_id);
    let own = &setup.server.cells[0];
    let revoked = setup.sponsor.signed(own, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let again = agent_sends(&setup, b"revoked").await;
    assert_eq!(again.status, StatusCode::FORBIDDEN);
    // The capture saw both refusals, and no forward behind either.
    let text = lines.text();
    assert_eq!(refused_lines(&text), 2);
    assert!(!forwarded(&text));
    assert!(kinds(&mailbox(&setup.server.cells[1], &setup.carl).await).is_empty());
    setup.server.stop().await;
}

/// A send to `cell` signed by `cells[0]` with `agent` as its statement.
async fn stated(server: &TestServer, group: &TestGroup, agent: &str) -> TestResponse {
    let request = Request::post(format!("/v1/groups/{}/messages", group.group_id))
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", b64url(&random_bytes(12)))
        .header("flare-forwarded-by", HOSTS[0])
        .header("flare-network", b64url(&random_bytes(32)))
        .header("flare-agent", agent);
    let request = request.body(Body::from(b"stated".to_vec())).unwrap();
    let signed = server.sign_as(0, 1, request).await;
    server.cells[1].send(signed).await
}

#[tokio::test]
async fn a_statement_about_an_agent_is_taken_only_from_its_own_cell() {
    let setup = setup(true).await;
    let (server, group) = (&setup.server, &setup.group);
    let home: &TestCell = &server.cells[1];
    // From a client, the header is dropped: a send without a token.
    let path = format!("/v1/groups/{}/messages", group.group_id);
    let agent_id = &setup.agent.agent_id;
    let by_client = Request::post(path)
        .header(header::CONTENT_TYPE, "message/mls")
        .header("idempotency-key", "client")
        .header(
            "flare-agent",
            format!("{agent_id}; refs={}", setup.agent_ref),
        );
    let by_client = home.send(by_client.body(Body::from("x")).unwrap()).await;
    assert_eq!(by_client.status, StatusCode::UNAUTHORIZED);
    // An agent of another cell than the signer.
    let foreign = AgentId::new(HOSTS[1]).unwrap();
    let foreign = stated(
        server,
        group,
        &format!("{foreign}; refs={}", setup.agent_ref),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    // A reference the group holds for a member of this cell, and one it
    // holds for nobody.
    let carl_ref = key_package_ref(&random_bytes(64), HOSTS[1]);
    let local = member_row(home, &group.group_id, &carl_ref);
    assert!(local.is_none());
    let creator_ref: String = {
        let conn = support::server::db(home);
        let sql = "SELECT member_ref FROM group_members WHERE group_id = ?1 AND cell_host IS NULL";
        conn.query_row(sql, [&group.group_id], |row| row.get(0))
            .unwrap()
    };
    for reference in [creator_ref, carl_ref] {
        let answer = stated(server, group, &format!("{agent_id}; refs={reference}")).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{reference}");
    }
    assert!(messages(&mailbox(home, &setup.carl).await).is_empty());
    setup.server.stop().await;
}

#[tokio::test]
async fn an_agent_statement_on_a_persons_reference_is_refused() {
    let mut setup = setup(true).await;
    let dan = TestClient::new_account(&setup.server.cells[0]).await;
    let dan_refs = claimed_refs(&setup.server.cells[0], &dan).await;
    let home = &setup.server.cells[1];
    let welcomes = vec![welcome(&dan_refs, b"w")];
    let committed = setup.group.commit(home, welcomes, &[]).await;
    assert_eq!(committed.status, StatusCode::OK, "{:?}", committed.body);
    setup.server.settle().await;
    let row = member_row(home, &setup.group.group_id, &dan_refs[0]).unwrap();
    assert_eq!(row.1.as_deref(), Some(dan.id()));
    let (server, group) = (&setup.server, &setup.group);
    let agent_id = &setup.agent.agent_id;
    let on_dan = stated(server, group, &format!("{agent_id}; refs={}", dan_refs[0])).await;
    assert_eq!(on_dan.status, StatusCode::FORBIDDEN);
    // Under its own reference, the same statement is taken.
    let own = stated(
        server,
        group,
        &format!("{agent_id}; refs={}", setup.agent_ref),
    )
    .await;
    assert_eq!(own.status, StatusCode::ACCEPTED, "{:?}", own.body);
    setup.server.stop().await;
}
