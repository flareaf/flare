//! What bounds an agent beyond its own token (docs/guidelines/agents.md A1,
//! A4): no commit moves a group past a revoked agent except the one that
//! removes it, an agent keeps 500 key packages at most, and an account
//! sponsors 20 live agents at most.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::{Method, StatusCode};
use support::agent::{TestAgent, approve, credential, decide, detailed, packages, pair_agent};
use support::client::{TestClient, random_bytes};
use support::group::{TestGroup, welcome};
use support::{TestCell, key_package_ref};

/// A sponsor, its agent, a group the agent was welcomed into, and the
/// reference that names the agent there.
async fn agent_in_a_group(cell: &TestCell) -> (TestClient, TestAgent, TestGroup, String) {
    let sponsor = TestClient::new_account(cell).await;
    let agent = pair_agent(cell, &sponsor, 30).await;
    let mut group = TestGroup::create(cell, &sponsor).await;
    let reference = key_package_ref(&agent.key_packages[0], &cell.host);
    let welcomes = vec![welcome(std::slice::from_ref(&reference), b"welcome")];
    assert_eq!(
        group.commit(cell, welcomes, &[]).await.status,
        StatusCode::OK
    );
    (sponsor, agent, group, reference)
}

#[tokio::test]
async fn only_a_commit_that_removes_a_revoked_agent_moves_the_group_on() {
    let cell = TestCell::start().await;
    let (sponsor, agent, mut group, reference) = agent_in_a_group(&cell).await;
    let path = format!("/v1/agents/{}", agent.agent_id);
    let revoked = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    // A stolen host's own commit, or any member's, that keeps the agent.
    let kept = group.commit(&cell, Vec::new(), &[]).await;
    assert_eq!(kept.status, StatusCode::CONFLICT);
    assert_eq!(kept.json()["detail"], "remove the revoked agent");
    let epoch = group.epoch;
    // The removal the sponsor's device sends with the revocation.
    let removed = group.remove(&cell, &[reference]).await;
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(group.epoch, epoch + 1);
    assert_eq!(
        group.commit(&cell, Vec::new(), &[]).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_agent_keeps_500_key_packages_at_most() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 30).await;
    let path = format!("/v1/agents/{}/credential", agent.agent_id);
    let key = agent.client.device_key();
    let renew = |count: usize| {
        let packages: Vec<Vec<u8>> = (0..count).map(|_| random_bytes(64)).collect();
        credential(&sponsor, &key, 30, &cell, &packages)
    };
    // Two from the pairing, then 4 × 100 and 98: 500.
    for count in [100, 100, 100, 100, 98] {
        let renewed = sponsor
            .signed(&cell, Method::PUT, &path, Some(renew(count)))
            .await;
        assert_eq!(renewed.status, StatusCode::OK);
    }
    let over = sponsor
        .signed(&cell, Method::PUT, &path, Some(renew(1)))
        .await;
    assert_eq!(over.status, StatusCode::CONFLICT);
    assert_eq!(over.json()["detail"], "key packages kept");
}

#[tokio::test]
async fn an_account_sponsors_20_live_agents_at_most() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let mut agents = Vec::new();
    for _ in 0..20 {
        agents.push(pair_agent(&cell, &sponsor, 30).await);
    }
    let (host, id) = detailed(&cell, &sponsor).await;
    let key = host.agent.device_key();
    let body = approve(credential(&sponsor, &key, 30, &cell, &packages()));
    let refused = decide(&cell, &sponsor, &id, body.clone()).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.json()["detail"], "the account has 20 agents");
    // A revoked agent is no longer counted.
    let path = format!("/v1/agents/{}", agents[0].agent_id);
    let revoked = sponsor.signed(&cell, Method::DELETE, &path, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    assert_eq!(
        decide(&cell, &sponsor, &id, body).await.status,
        StatusCode::OK
    );
}
