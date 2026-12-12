//! Renewal only moves an agent's end later (docs/guidelines/agents.md A3):
//! a stale sibling or a retried older renewal never shortens it, and the
//! current credential sent again only adds its key packages.

use axum::http::Method;

use super::support::agent::{credential, packages, pair_agent, rfc3339};
use super::{StatusCode, TestCell, TestClient, TestGroup, renew, welcome_package};

#[tokio::test]
async fn a_renewal_never_shortens_the_credential() {
    let cell = TestCell::start().await;
    let sponsor = TestClient::new_account(&cell).await;
    let sibling = sponsor.add_device(&cell).await;
    let agent = pair_agent(&cell, &sponsor, 1).await;
    let key = agent.client.device_key();
    let longer = credential(&sponsor, &key, 30, &cell, &[]);
    let shorter = credential(&sibling, &key, 7, &cell, &[]);
    let end = rfc3339(cell.clock.unix() + 30 * 86_400);
    let renewed = renew(&cell, &sponsor, &agent.agent_id, longer).await;
    assert_eq!(renewed.status, StatusCode::OK);

    // The sibling's older, shorter renewal lands late.
    let late = renew(&cell, &sibling, &agent.agent_id, shorter).await;
    assert_eq!(late.status, StatusCode::CONFLICT);
    assert_eq!(late.json()["code"], "renewal_outdated");
    let listed = sponsor.signed(&cell, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed.json()[0]["expires_at"], end);

    // The current credential again keeps its end and adds its key packages.
    let fresh = packages();
    let again = credential(&sponsor, &key, 30, &cell, &fresh);
    let retried = renew(&cell, &sponsor, &agent.agent_id, again).await;
    assert_eq!(retried.status, StatusCode::OK);
    assert_eq!(retried.json()["expires_at"], end);
    let mut group = TestGroup::create(&cell, &sponsor).await;
    let welcomed = welcome_package(&cell, &mut group, &fresh[0]).await;
    assert_eq!(welcomed, StatusCode::OK);

    // A later end still renews, from either device.
    cell.advance(60);
    let later = credential(&sibling, &key, 30, &cell, &[]);
    let moved = renew(&cell, &sibling, &agent.agent_id, later).await;
    assert_eq!(moved.status, StatusCode::OK);
    let end = rfc3339(cell.clock.unix() + 30 * 86_400);
    assert_eq!(moved.json()["expires_at"], end);
}
